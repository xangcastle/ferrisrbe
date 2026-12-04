"""Coverage of src and crates by module and by file, as Markdown, measured with this module as the workspace.

Reads the lcov reports of the unit tests and the one of the end-to-end tests
(the `coverage.dat` that `bazel coverage` leaves in each test's testlogs) and
prints, for every module and every file, its instrumented lines and the share
each suite covers, alone and together. Lines of `#[cfg(test)] mod` blocks are
left out: they are the tests themselves, not code under test.
"""

import argparse
import collections
import os
import re
import sys

SOURCE_ROOTS = ("src/", "crates/")


def covered_lines(path):
    """Map each source file under SOURCE_ROOTS to its instrumented and covered line numbers.

    Args:
        path: An lcov report.

    Returns:
        A dict from file to a pair of sets: instrumented lines, covered lines.
    """
    files = collections.defaultdict(lambda: (set(), set()))
    current = None
    with open(path, encoding="utf-8") as report:
        for line in report:
            line = line.strip()
            if line.startswith("SF:"):
                name = line[3:]
                current = name if name.startswith(SOURCE_ROOTS) else None
            elif line.startswith("DA:") and current:
                number, hits = line[3:].split(",")[:2]
                instrumented, covered = files[current]
                instrumented.add(int(number))
                if int(hits) > 0:
                    covered.add(int(number))
    return files


def test_lines(path):
    """Line numbers of the `#[cfg(test)] mod` blocks of a Rust source file.

    Braces are counted per line, so a brace inside a string literal of the
    module header can shift the end of the block.

    Args:
        path: The source file.

    Returns:
        The set of 1-based line numbers inside those blocks, attribute included.
    """
    with open(path, encoding="utf-8") as source:
        lines = source.read().splitlines()
    inside = set()
    for start, line in enumerate(lines):
        if line.strip() != "#[cfg(test)]" or start + 1 >= len(lines):
            continue
        if not re.match(r"\s*(pub(\([^)]*\))? )?mod \w+\s*\{", lines[start + 1]):
            continue
        depth = 0
        for end in range(start + 1, len(lines)):
            depth += lines[end].count("{") - lines[end].count("}")
            if depth <= 0:
                break
        inside.update(range(start + 1, end + 2))
    return inside


def without_tests(files, root):
    """Drop the lines of test modules from every file of a report.

    Args:
        files: The result of covered_lines.
        root: The workspace the source paths are relative to.

    Returns:
        The same mapping without the test-module lines.
    """
    cleaned = {}
    for name, (instrumented, covered) in files.items():
        source = os.path.join(root, name)
        skip = test_lines(source) if os.path.exists(source) else set()
        cleaned[name] = (instrumented - skip, covered - skip)
    return cleaned


def relative(name):
    """A source file without its source root."""
    root = next(root for root in SOURCE_ROOTS if name.startswith(root))
    return name[len(root) :]


def module_of(name):
    """The crate of a source file, or its top-level module under src."""
    return relative(name).split("/")[0]


def merged(reports):
    """The union of several results of covered_lines."""
    files = collections.defaultdict(lambda: (set(), set()))
    for report in reports:
        for name, (instrumented, covered) in report.items():
            files[name][0].update(instrumented)
            files[name][1].update(covered)
    return files


def percent(part, whole):
    """A share as a percentage with one decimal, or a dash when there is nothing to cover."""
    return f"{100 * part / whole:.1f}" if whole else "-"


def rows(groups, unit, e2e):
    """One Markdown row per group: instrumented lines and the share each suite covers.

    Args:
        groups: A dict from row name to the files it aggregates.
        unit: The covered lines of the unit tests, per file.
        e2e: The covered lines of the end-to-end tests, per file.

    Yields:
        Markdown table rows, largest group first.
    """
    totals = []
    for name, files in groups.items():
        instrumented = covered_unit = covered_e2e = covered_any = 0
        for file in files:
            lines = unit.get(file, (set(), set()))[0] | e2e.get(file, (set(), set()))[0]
            by_unit = unit.get(file, (set(), set()))[1] & lines
            by_e2e = e2e.get(file, (set(), set()))[1] & lines
            instrumented += len(lines)
            covered_unit += len(by_unit)
            covered_e2e += len(by_e2e)
            covered_any += len(by_unit | by_e2e)
        totals.append((instrumented, name, covered_unit, covered_e2e, covered_any))
    for instrumented, name, covered_unit, covered_e2e, covered_any in sorted(
        totals, reverse=True
    ):
        yield (
            f"| `{name}` | {instrumented} | {percent(covered_unit, instrumented)} "
            f"| {percent(covered_e2e, instrumented)} | {percent(covered_any, instrumented)} |"
        )


def main():
    """Print the module and file tables for the two reports given on the command line."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--unit", required=True, nargs="+", help="lcov reports of the unit tests"
    )
    parser.add_argument("--e2e", required=True, help="lcov report of e2e_test")
    args = parser.parse_args()

    root = os.environ.get("BUILD_WORKSPACE_DIRECTORY", os.getcwd())
    unit = without_tests(merged(covered_lines(path) for path in args.unit), root)
    e2e = without_tests(covered_lines(args.e2e), root)
    files = sorted(set(unit) | set(e2e))
    by_module = collections.defaultdict(list)
    for file in files:
        by_module[module_of(file)].append(file)

    header = [
        "| {} | Lines | Unit % | E2E % | Both % |",
        "| --- | ---: | ---: | ---: | ---: |",
    ]
    out = sys.stdout
    out.write("\n".join([header[0].format("Module"), header[1]]) + "\n")
    out.write("\n".join(rows({"total": files}, unit, e2e)) + "\n")
    out.write("\n".join(rows(by_module, unit, e2e)) + "\n\n")
    out.write("\n".join([header[0].format("File"), header[1]]) + "\n")
    out.write(
        "\n".join(rows({relative(file): [file] for file in files}, unit, e2e)) + "\n"
    )


if __name__ == "__main__":
    main()
