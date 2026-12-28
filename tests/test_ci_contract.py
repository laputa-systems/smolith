import json
import re
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def load_toml(path):
    with path.open("rb") as file:
        return tomllib.load(file)


class ForgePin(unittest.TestCase):
    def setUp(self):
        self.channel = load_toml(ROOT / "rust-toolchain.toml")["toolchain"]["channel"]

    def test_locked_forge_version_matches_the_pinned_nightly(self):
        self.assertRegex(self.channel, r"^nightly-\d{4}-\d{2}-\d{2}$")
        lock = json.loads((ROOT / ".github" / "tools.lock.json").read_text(encoding="utf-8"))
        version = lock["tools"]["forge"]["version"]
        suffix = "nightly" + self.channel.removeprefix("nightly-").replace("-", "")
        self.assertTrue(version.endswith("." + suffix), version)

    def test_workflow_toolchain_inputs_match_the_pinned_nightly(self):
        for path in sorted((ROOT / ".github" / "workflows").glob("*.yml")):
            text = path.read_text(encoding="utf-8")
            for toolchain in re.findall(r"^\s+toolchain: (\S+)$", text, re.MULTILINE):
                self.assertEqual(toolchain, self.channel, path.name)

    def test_forge_env_disables_llvm_fallback(self):
        settings = [
            line.strip()
            for line in (ROOT / ".github" / "forge.env").read_text(encoding="utf-8").splitlines()
            if line.strip() and not line.lstrip().startswith("#")
        ]
        self.assertIn("FORGE_NO_LLVM_FALLBACK=1", settings)


if __name__ == "__main__":
    unittest.main()
