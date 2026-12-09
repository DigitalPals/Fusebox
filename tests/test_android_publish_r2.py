import importlib.machinery
import importlib.util
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "android/scripts/publish-r2"


def load_module():
    loader = importlib.machinery.SourceFileLoader("fusebox_publish_r2", str(SCRIPT))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    assert spec is not None
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


class PublishR2Tests(unittest.TestCase):
    def test_manifest_signs_and_verifies_round_trip(self):
        mod = load_module()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            priv = tmp_path / "key.pem"
            pub = tmp_path / "key.pub"
            subprocess.run(
                ["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", str(priv)],
                check=True, capture_output=True,
            )
            subprocess.run(
                ["openssl", "pkey", "-in", str(priv), "-pubout", "-out", str(pub)],
                check=True, capture_output=True,
            )

            apk = tmp_path / "fusebox-1.0.9-sideload.apk"
            apk.write_bytes(b"fake-apk-bytes")
            digest, size = mod.sha256_file(apk)

            manifest = mod.build_manifest(
                version="1.0.9",
                version_code=10,
                download_url="https://download.cybex.net/fusebox/android/fusebox-1.0.9-sideload.apk",
                size_bytes=size,
                sha256_hex=digest,
                key_path=priv,
                release_notes="Signed manifest test",
            )
            verified = mod.verify_manifest(manifest, pub)
            self.assertEqual(verified["version"], "1.0.9")
            self.assertEqual(verified["versionCode"], 10)
            self.assertEqual(verified["sha256"], digest)
            self.assertEqual(verified["sizeBytes"], size)

            # Tampering must fail verification
            env = json.loads(manifest.decode("utf-8"))
            env["payload"] = env["payload"].replace("1.0.9", "1.0.8")
            with self.assertRaises(mod.PublishError):
                mod.verify_manifest(json.dumps(env).encode("utf-8"), pub)

    def test_dry_run_exits_zero(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            priv = tmp_path / "key.pem"
            apk = tmp_path / "fusebox.apk"
            apk.write_bytes(b"apk-content")
            subprocess.run(
                ["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", str(priv)],
                check=True, capture_output=True,
            )
            res = subprocess.run(
                [
                    "python3", str(SCRIPT),
                    "--apk", str(apk),
                    "--version", "1.0.9",
                    "--code", "10",
                    "--signing-key", str(priv),
                    "--dry-run",
                ],
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("https://download.cybex.net/fusebox/android/fusebox-1.0.9-sideload.apk", res.stdout)


if __name__ == "__main__":
    unittest.main()
