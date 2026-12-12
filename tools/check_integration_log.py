"""Require named libtest successes and evidence from optional fixture branches."""
import argparse
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path)
    parser.add_argument("tests", nargs="+")
    parser.add_argument("--fixture", action="append", default=[])
    args = parser.parse_args()

    # Use --format pretty --color never and keep stdio captured so that
    # output cannot split the test result lines. --show-output adds markers.
    lines = set(args.log.read_text(encoding="utf-8", errors="replace").splitlines())
    missing = [name for name in args.tests if f"test {name} ... ok" not in lines]
    missing.extend(f"fixture {name}" for name in args.fixture if f"arcnix-fixture-ok {name}" not in lines)
    if missing:
        raise SystemExit("Missing successful integration checks: " + ", ".join(missing))


if __name__ == "__main__":
    main()
