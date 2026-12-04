"""Tests for the coverage summary of src and crates."""

import os
import tempfile
import textwrap
import unittest

import summary


class SummaryTest(unittest.TestCase):
    def write(self, directory, name, text):
        path = os.path.join(directory, name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as out:
            out.write(textwrap.dedent(text))
        return path

    def test_reads_instrumented_and_covered_lines_of_rbe_sources_only(self):
        with tempfile.TemporaryDirectory() as directory:
            report = self.write(
                directory,
                "coverage.dat",
                """\
                SF:src/cas/mod.rs
                DA:3,0
                DA:4,2
                end_of_record
                SF:external/crate/src/lib.rs
                DA:1,5
                end_of_record
                """,
            )
            self.assertEqual(
                summary.covered_lines(report),
                {"src/cas/mod.rs": ({3, 4}, {4})},
            )

    def test_merges_the_reports_of_several_crates(self):
        merged = summary.merged(
            [
                {"src/a.rs": ({1, 2}, {1})},
                {
                    "src/a.rs": ({2, 3}, {3}),
                    "crates/core/src/b.rs": ({1}, set()),
                },
            ]
        )
        self.assertEqual(merged["src/a.rs"], ({1, 2, 3}, {1, 3}))
        self.assertEqual(summary.module_of("crates/core/src/b.rs"), "core")
        self.assertEqual(summary.module_of("src/cas/mod.rs"), "cas")

    def test_finds_the_lines_of_test_modules_wherever_they_are(self):
        with tempfile.TemporaryDirectory() as directory:
            source = self.write(
                directory,
                "lib.rs",
                """\
                fn code() {}

                #[cfg(test)]
                mod tests {
                    fn helper() {
                        let _ = 1;
                    }
                }

                fn more_code() {}
                """,
            )
            self.assertEqual(summary.test_lines(source), {3, 4, 5, 6, 7, 8})

    def test_union_of_suites_without_test_lines(self):
        with tempfile.TemporaryDirectory() as directory:
            self.write(
                directory,
                "src/cas/mod.rs",
                """\
                fn a() {}
                fn b() {}
                #[cfg(test)]
                mod tests {
                    fn t() {}
                }
                """,
            )
            name = "src/cas/mod.rs"
            unit = summary.without_tests({name: ({1, 2, 5}, {1, 5})}, directory)
            e2e = summary.without_tests({name: ({1, 2}, {2})}, directory)
            self.assertEqual(
                list(summary.rows({"cas": [name]}, unit, e2e)),
                ["| `cas` | 2 | 50.0 | 50.0 | 100.0 |"],
            )


if __name__ == "__main__":
    unittest.main()
