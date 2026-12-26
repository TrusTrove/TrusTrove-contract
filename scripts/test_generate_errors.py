import unittest
from pathlib import Path
from generate_errors import parse_errors

class ErrorGeneratorTests(unittest.TestCase):
    def test_parse_errors_simple(self):
        sample = '''
#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TestError {
    /// First error
    Foo = 1,
    /// Second error
    Bar = 2,
}
'''
        tmp = Path("/tmp/test_errors.rs")
        tmp.write_text(sample)
        result = parse_errors(tmp)
        self.assertEqual(result, [(1, "Foo", "First error"), (2, "Bar", "Second error")])

if __name__ == "__main__":
    unittest.main()
