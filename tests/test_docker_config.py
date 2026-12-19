"""Docker compose and docs must default to loopback and persist usage data."""

from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parent.parent


def read(path):
    return (ROOT / path).read_text(encoding="utf-8")


def section(text, name):
    """Check the shipped Compose snippets without requiring Docker on CI."""
    body = text.split(f"\n    {name}:\n", 1)[1]
    return [line.strip() for line in re.split(r"(?m)^    [^ ]", body, maxsplit=1)[0].splitlines()
            if line.strip() and not line.lstrip().startswith("#")]


class DockerConfigTests(unittest.TestCase):
    def setUp(self):
        self.compose = read("docker-compose.yml")
        self.install = read("docs/install.md")
        self.moving = read("docs/moving.md")

    def test_compose_preserves_image_and_sets_persistent_config_path(self):
        self.assertIn("image: ${CLI_PROXY_IMAGE:-ghcr.io/digitalpals/fusebox:latest}", self.compose)
        self.assertIn("- FUSEBOX_CONFIG=/data/config.yaml", section(self.compose, "environment"))

    def test_compose_binds_all_ports_including_oauth_to_loopback_by_default(self):
        self.assertCountEqual(section(self.compose, "ports"), [
            '- "${FUSEBOX_BIND_HOST:-127.0.0.1}:8317:8317"',
            '- "127.0.0.1:1455:1455"',
            '- "127.0.0.1:54545:54545"',
            '- "127.0.0.1:51121:51121"',
        ])

    def test_compose_persists_data_and_preserves_existing_host_config_and_auth_vars(self):
        self.assertNotRegex(self.compose, r"(?m)^volumes:\s*$")
        self.assertEqual(section(self.compose, "volumes"), [
            "- ${FUSEBOX_DATA_PATH:-./data}:/data",
            "- type: bind",
            "source: ${CLI_PROXY_CONFIG_PATH:-./config.yaml}",
            "target: /data/config.yaml",
            "bind:",
            "create_host_path: false",
            "- ${CLI_PROXY_AUTH_PATH:-./auths}:/root/.cli-proxy-api",
        ])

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
