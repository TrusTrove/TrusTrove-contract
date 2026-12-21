import tempfile, unittest
from pathlib import Path
from check_api_surface import CONTRACTS, collect, diff, parse_manifest, render

SRC = """
#[contractimpl]
impl Example {
    pub fn beta(env: Env, amount: u128) -> bool { amount > 0 }
    pub fn alpha(env: Env, to: Address) {}
}
"""

SRC_CHANGED = """
#[contractimpl]
impl Example {
    pub fn beta(env: Env, amount: u128) -> bool { amount > 0 }
    pub fn gamma(env: Env, to: Address, amount: i128) {}
}
"""


class ApiSurfaceTests(unittest.TestCase):
    def test_render_parse_roundtrip_and_sorted_sections(self):
        surface = {c: ["alpha(to: Address) -> ()", "beta(amount: u128) -> bool"] for c in CONTRACTS}
        self.assertEqual(parse_manifest(render(surface)), surface)

    def test_collect_is_deterministic_regardless_of_declaration_order(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for contract in CONTRACTS:
                path = root / "contracts" / contract / "src" / "lib.rs"
                path.parent.mkdir(parents=True)
                path.write_text(SRC)
            first = collect(root)
            # Reverse declaration order: the snapshot must not change.
            for contract in CONTRACTS:
                path = root / "contracts" / contract / "src" / "lib.rs"
                path.write_text(SRC.replace(
                    "    pub fn beta(env: Env, amount: u128) -> bool { amount > 0 }\n"
                    "    pub fn alpha(env: Env, to: Address) {}",
                    "    pub fn alpha(env: Env, to: Address) {}\n"
                    "    pub fn beta(env: Env, amount: u128) -> bool { amount > 0 }",
                ))
            self.assertEqual(collect(root), first)
            self.assertEqual(
                first["escrow"],
                ["alpha(to: Address) -> ()", "beta(amount: u128) -> bool"],
            )

    def test_diff_flags_added_removed_and_resigned_entry_points(self):
        old = {"escrow": ["alpha(to: Address) -> ()", "beta(amount: u128) -> bool"]}
        new = {"escrow": ["beta(amount: u128) -> bool", "gamma(to: Address, amount: i128) -> ()"]}
        problems = diff(old, new)
        self.assertEqual(len(problems), 2)
        self.assertTrue(any("added entry point" in p and "gamma" in p for p in problems))
        self.assertTrue(any("removed or re-signed" in p and "alpha" in p for p in problems))
        self.assertEqual(diff(old, old), [])

    def test_parse_manifest_ignores_header_until_first_section(self):
        surface = parse_manifest("# comment\n\n[escrow]\nlock(amount: u128) -> bool\n")
        self.assertEqual(surface, {"escrow": ["lock(amount: u128) -> bool"]})


if __name__ == "__main__":
    unittest.main()
