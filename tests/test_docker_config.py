"""Docker compose and docs must default to loopback and persist usage data."""

from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parent.parent


def read(path):
    return (ROOT / path).read_text(encoding="utf-8")


def compose_section(text, name):
    """Return non-empty, non-comment lines inside `services.fusebox.<name>`."""
    lines = text.splitlines()
    collecting = False
    section = []
    for line in lines:
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(line) - len(line.lstrip(" "))
        if indent == 4 and stripped == f"{name}:":
            collecting = True
            continue
        if collecting:
            if indent <= 4:
                break
            section.append((indent, stripped))
    return section


def parse_volumes(lines):
    """Parse short (`- src:dst`) and long (`- type: bind ...`) volume entries."""
    entries = []
    current = None
    nested = None
    for indent, stripped in lines:
        if indent == 6 and stripped.startswith("- "):
            item = stripped[2:].strip()
            if ":" in item and not item.startswith(("type:", "source:", "target:", "bind:")):
                current = {"short": item.strip("\"'")}
                entries.append(current)
                nested = None
            else:
                current = {}
                entries.append(current)
                nested = None
                key, _, value = item.partition(":")
                current[key.strip()] = value.strip().strip("\"'")
            continue
        if current is None:
            continue
        key, _, value = stripped.partition(":")
        key, value = key.strip(), value.strip().strip("\"'")
        if indent == 8:
            if value == "":
                nested = {}
                current[key] = nested
            else:
                nested = None
                current[key] = value
        elif indent > 8 and nested is not None:
            nested[key] = value
    return entries


def expand_default(value):
    """Expand `${VAR:-default}` to `default` for default-mode assertions."""
    return re.sub(r"\$\{[^:}]+:-([^}]*)\}", r"\1", value)


class DockerConfigTests(unittest.TestCase):
    def setUp(self):
        self.compose = read("docker-compose.yml")
        self.install = read("docs/install.md")
        self.moving = read("docs/moving.md")

    def test_compose_preserves_image_and_sets_persistent_config_path(self):
        self.assertIn("image: ${CLI_PROXY_IMAGE:-ghcr.io/digitalpals/fusebox:latest}", self.compose)
        env_items = [s[2:].strip().strip("\"'") for _, s in compose_section(self.compose, "environment") if s.startswith("- ")]
        self.assertIn("FUSEBOX_CONFIG=/data/config.yaml", env_items)

    def test_compose_binds_all_ports_including_oauth_to_loopback_by_default(self):
        raw_ports = [s[2:].strip().strip("\"'") for _, s in compose_section(self.compose, "ports") if s.startswith("- ")]
        self.assertEqual(len(raw_ports), 4)
        defaults = [expand_default(p) for p in raw_ports]
        self.assertEqual(
            defaults,
            [
                "127.0.0.1:8317:8317",
                "127.0.0.1:1455:1455",
                "127.0.0.1:54545:54545",
                "127.0.0.1:51121:51121",
            ],
        )
        # Main API/dashboard port supports explicit host opt-in; OAuth callback ports stay loopback.
        self.assertIn("${FUSEBOX_BIND_HOST:-127.0.0.1}:8317:8317", raw_ports)
        for port in ("1455", "54545", "51121"):
            self.assertIn(f"127.0.0.1:{port}:{port}", raw_ports)

    def test_compose_persists_data_and_preserves_existing_host_config_and_auth_vars(self):
        volumes = parse_volumes(compose_section(self.compose, "volumes"))
        self.assertEqual(len(volumes), 3)

        # No top-level anonymous volume definitions and no anonymous mounts without a host source.
        self.assertNotRegex(self.compose, r"(?m)^volumes:\s*$")
        for vol in volumes:
            if "short" in vol:
                parts = vol["short"].rsplit(":", 1)
                self.assertEqual(len(parts), 2, f"volume must have host source and container target: {vol}")
                self.assertTrue(parts[0].strip(), f"anonymous volume forbidden: {vol}")
                self.assertTrue(parts[1].startswith("/"), f"container target must be absolute: {vol}")
            else:
                self.assertEqual(vol.get("type"), "bind")
                self.assertTrue(vol.get("source"), f"bind mount must name a host source: {vol}")
                self.assertTrue(vol.get("target", "").startswith("/"), f"container target must be absolute: {vol}")

        short_mounts = {v["short"] for v in volumes if "short" in v}
        self.assertIn("${FUSEBOX_DATA_PATH:-./data}:/data", short_mounts)
        self.assertIn("${CLI_PROXY_AUTH_PATH:-./auths}:/root/.cli-proxy-api", short_mounts)

        config_mounts = [v for v in volumes if v.get("target") == "/data/config.yaml"]
        self.assertEqual(len(config_mounts), 1)
        cfg = config_mounts[0]
        self.assertEqual(cfg.get("source"), "${CLI_PROXY_CONFIG_PATH:-./config.yaml}")
        self.assertEqual(cfg.get("bind", {}).get("create_host_path"), "false")

    def test_docker_docs_avoid_blank_config_and_document_default_nonroot_and_migration(self):
        self.assertNotIn("touch config.yaml", self.install)
        self.assertIn("-p 127.0.0.1:8317:8317", self.install)
        self.assertIn("-e FUSEBOX_CONFIG=/data/config.yaml", self.install)
        self.assertIn("-v ./data:/data -v ./auths:/root/.cli-proxy-api", self.install)
        self.assertIn("-v ./data:/data -v ./auths:/home/nonroot/.fusebox", self.install)
        self.assertIn("65532", self.install)
        self.assertIn("management-key:", self.install)
        self.assertIn("named-clients:", self.install)
        self.assertIn("database: /data/usage.sqlite3", self.install)

        for doc_name, text in (("docs/install.md", self.install), ("docs/moving.md", self.moving)):
            self.assertIn("/usr/local/bin/fusebox", text, doc_name)
            self.assertIn("--config /CLIProxyAPI/config.yaml", text, doc_name)
            self.assertIn("usage backup /root/.cli-proxy-api/usage-backup.sqlite3", text, doc_name)
            self.assertIn("--config /home/nonroot/config.yaml", text, doc_name)
            self.assertIn("usage backup /home/nonroot/.fusebox/usage-backup.sqlite3", text, doc_name)
            self.assertIn("data/usage.sqlite3", text, doc_name)


if __name__ == "__main__":
    unittest.main()
