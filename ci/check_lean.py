"""Use the same Lean release and source set on Windows and GitHub Actions."""

import subprocess
from pathlib import Path


def main() -> None:
    root = Path(__file__).resolve().parents[1]
    for folder in ("formal", "lean"):
        sources = sorted((root / folder).glob("*.lean"))
        if not sources:
            raise SystemExit(f"No Lean sources in {folder}")
        for source in sources:
            path = source.relative_to(root)
            print(f"Checking {path}", flush=True)
            subprocess.run(
                ["mise", "x", "lean@4.30.0", "--", "lean", "-DwarningAsError=true", str(path)],
                cwd=root,
                check=True,
            )


if __name__ == "__main__":
    main()
