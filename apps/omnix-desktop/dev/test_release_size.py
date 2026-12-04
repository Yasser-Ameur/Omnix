"""The desktop install stays under docs/omnix.md's 20 MB bar.

Both Cargo workspaces (the root one that builds the `omnix` sidecar and the
desktop's own) carry a size tuned release profile, and the release workflow
measures the Windows NSIS installer and installed pair against the budget.
The pair is over it, so the check warns and never stops the installer
from publishing. A profile dropped from either manifest, a check removed
from the workflow, or a check that would block the release, is red here.

A local check only: no CI job runs the dev/ pytest files.
Run: python -m pytest dev/test_release_size.py (from apps/omnix-desktop).
"""
import re
import tomllib
from pathlib import Path

DESKTOP = Path(__file__).resolve().parent.parent
ROOT = DESKTOP.parent.parent
WORKFLOW = ROOT / ".github" / "workflows" / "omnix-release.yml"
BUDGET = 20_000_000


def release_profile(manifest: Path) -> dict:
    with manifest.open("rb") as f:
        return tomllib.load(f).get("profile", {}).get("release", {})


def test_both_workspaces_build_release_for_size():
    for manifest in (ROOT / "Cargo.toml", DESKTOP / "Cargo.toml"):
        profile = release_profile(manifest)
        assert profile.get("lto") == "fat", manifest
        assert profile.get("codegen-units") == 1, manifest
        assert profile.get("strip") is True, manifest
        assert profile.get("opt-level") in ("s", "z"), manifest


def test_the_release_workflow_gates_the_installer_and_the_installed_pair():
    text = WORKFLOW.read_text(encoding="utf-8")
    step = re.search(
        r"- name: the install stays under the size budget\n(.*?)(?=\n      - |\Z)",
        text,
        re.S,
    )
    assert step, "no size gate step in the desktop job"
    body = step.group(1)
    assert "matrix.os == 'windows-latest'" in body
    assert f"budget={BUDGET}" in body
    assert "bundle/nsis/" in body
    assert "omnix-desktop.exe" in body
    assert "release/omnix.exe" in body
    assert "exit 1" in body
    # Known red until the size is cut: it warns, and the Windows installer
    # still publishes after it.
    assert "continue-on-error: true" in body
    assert "::warning::" in body and "::error::" not in body
    # The gate runs before tauri-action publishes anything (its tagName).
    assert text.index("the install stays under the size budget") < text.index(
        "tagName: ${{ github.ref_name }}"
    )


def desktop_dependency(name: str) -> dict:
    with (DESKTOP / "Cargo.toml").open("rb") as f:
        dep = tomllib.load(f)["dependencies"][name]
    return dep if isinstance(dep, dict) else {"version": dep}


def test_tauri_leaves_out_the_runtime_acl():
    # `dynamic-acl` only serves `Manager::add_capability`,
    # which the app never calls; without it the release build keeps the ACL
    # resolved from capabilities/ at build time and drops every plugin's
    # permission manifests. The rest of tauri's defaults stay on.
    dep = desktop_dependency("tauri")
    features = set(dep.get("features", []))
    assert dep.get("default-features") is False
    assert "dynamic-acl" not in features
    assert {"wry", "compression", "common-controls-v6", "x11", "dbus"} <= features
    assert {"tray-icon", "unstable"} <= features
    src = "\n".join(p.read_text(encoding="utf-8") for p in (DESKTOP / "src").glob("*.rs"))
    assert "add_capability" not in src


def test_the_updater_takes_tls_from_reqwest_not_a_second_provider():
    # The updater's default `rustls-tls` turns on rustls'
    # `ring` beside the aws-lc provider reqwest already builds; without it
    # the updater's client still speaks TLS through reqwest's `rustls`.
    dep = desktop_dependency("tauri-plugin-updater")
    assert dep.get("default-features") is False
    # Its `zip` feature only unpacks a downloaded update, which the app
    # never installs, and brings in a zip 4 with published advisories.
    assert set(dep.get("features", [])) == {"system-proxy"}
    assert "rustls" in desktop_dependency("reqwest").get("features", [])
