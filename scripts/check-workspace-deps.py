#!/usr/bin/env python3
"""Check direct workspace-crate dependency boundaries.

Cargo prevents cycles in normal dependencies, but dev-dependency cycles are
allowed and future workspace splits can make non-adjacent layers possible.
This check makes the intended boundaries explicit for every dependency kind
(normal, dev, and build), including optional path dependencies.

Run from anywhere in the repository:

    python3 scripts/check-workspace-deps.py
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path
from typing import Any

# Direct workspace dependencies each package may declare. The table is
# intentionally exhaustive: adding or removing a workspace member requires
# updating this boundary contract explicitly.
ALLOWED_WORKSPACE_DEPENDENCIES: dict[str, frozenset[str]] = {
    "egopulse-core": frozenset(),
    "egopulse-storage": frozenset({"egopulse-core"}),
    "egopulse-runtime": frozenset({"egopulse-core", "egopulse-storage"}),
    "egopulse-channels": frozenset(
        {"egopulse-core", "egopulse-storage", "egopulse-runtime"}
    ),
    "egopulse": frozenset(
        {
            "egopulse-core",
            "egopulse-storage",
            "egopulse-runtime",
            "egopulse-channels",
        }
    ),
}

DEPENDENCY_KIND_LABELS = {
    None: "normal",
    "normal": "normal",
    "dev": "dev",
    "build": "build",
}


def _canonical(path: str | Path) -> Path:
    return Path(path).resolve()


def _load_metadata() -> dict[str, Any]:
    cargo = os.environ.get("CARGO", "cargo")
    completed = subprocess.run(
        [cargo, "metadata", "--no-deps", "--format-version", "1"],
        check=False,
        capture_output=True,
        text=True,
    )
    if completed.returncode != 0:
        detail = completed.stderr.strip() or completed.stdout.strip()
        raise RuntimeError(
            f"cargo metadata failed with exit code {completed.returncode}: {detail}"
        )
    return json.loads(completed.stdout)


def validate_workspace_dependencies(metadata: dict[str, Any]) -> list[str]:
    """Return human-readable violations for the workspace metadata."""
    packages = metadata.get("packages", [])
    workspace_member_ids = set(metadata.get("workspace_members", []))

    workspace_packages = [
        package for package in packages if package.get("id") in workspace_member_ids
    ]

    package_name_by_path: dict[Path, str] = {}
    workspace_names: set[str] = set()
    for package in workspace_packages:
        name = package["name"]
        workspace_names.add(name)
        manifest_path = package.get("manifest_path")
        if manifest_path:
            package_name_by_path[_canonical(manifest_path).parent] = name

    violations: list[str] = []

    expected_names = set(ALLOWED_WORKSPACE_DEPENDENCIES)
    for missing in sorted(expected_names - workspace_names):
        violations.append(
            f"boundary matrix lists '{missing}', but it is not a workspace member"
        )
    for unknown in sorted(workspace_names - expected_names):
        violations.append(
            f"workspace member '{unknown}' is missing from the dependency boundary matrix"
        )

    for package in sorted(workspace_packages, key=lambda item: item["name"]):
        owner = package["name"]
        allowed = ALLOWED_WORKSPACE_DEPENDENCIES.get(owner)
        if allowed is None:
            continue

        for dependency in package.get("dependencies", []):
            raw_path = dependency.get("path")
            if not raw_path:
                continue

            dependency_path = _canonical(raw_path)
            target = package_name_by_path.get(dependency_path)
            if target is None:
                # Local path dependency outside the workspace: not a
                # workspace-layer boundary we own.
                continue

            if target in allowed:
                continue

            kind = dependency.get("kind")
            kind_label = DEPENDENCY_KIND_LABELS.get(kind, str(kind))
            comma = ", ".join(sorted(allowed)) if allowed else "(none)"
            rename = dependency.get("rename")
            alias = f" as '{rename}'" if rename else ""
            violations.append(
                f"{owner} -> {target}{alias} ({kind_label}): "
                f"allowed workspace dependencies for {owner}: {comma}"
            )

    return violations


def main() -> int:
    try:
        metadata = _load_metadata()
    except (OSError, RuntimeError, json.JSONDecodeError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1

    violations = validate_workspace_dependencies(metadata)
    if violations:
        print("workspace dependency boundary violations:", file=sys.stderr)
        for violation in violations:
            print(f"  - {violation}", file=sys.stderr)
        return 1

    print("workspace dependency boundaries OK")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
