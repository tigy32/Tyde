"""Recover one failed Linux x64 startup from the original same-source beta run."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import zipfile

from linux_renderer import verify_startup
import macos_release as release
import release_tool
from set_release_version import normalize_tag

TARGET = "x86_64-unknown-linux-gnu"
SERVER = "tyde-server-x86_64-unknown-linux-musl.zip"
FRAGMENT = f"update-{TARGET}.json"


def require(condition, message):
    if not condition:
        raise release.ControllerError(message)


def run(args, run_id, title, sha, conclusion):
    require(re.fullmatch(r"[1-9][0-9]*", run_id), "Expected explicit workflow run ID")
    info = release.provenance(args, run_id, controller_sha=sha)
    require(info["event"] == "workflow_dispatch" and info["head_branch"] == "main"
            and info["path"] == ".github/workflows/release.yml"
            and info["display_title"] == f"{title} {args.tag} @ {args.source_sha}"
            and info["conclusion"] == conclusion and info["run_attempt"] == 1,
            "Wrong run, source, attempt or workflow conclusion")


def verify(args):
    require(os.environ["GITHUB_REF"] == "refs/heads/main" and os.environ["GITHUB_RUN_ATTEMPT"] == "1"
            and os.environ["REQUEST_PUBLISH"] == "false" and re.fullmatch(r"v\d+\.\d+\.\d+-beta\.\d+", args.tag),
            "Only an explicit non-publishing beta dispatch on main is supported")
    release.context(args)
    run(args, args.fragments_run_id, "Release", args.source_sha, "failure")
    jobs = release.api(args, f"actions/runs/{args.fragments_run_id}/jobs?per_page=100")
    require(jobs["total_count"] == len(jobs["jobs"]), "Incomplete original job inventory")
    builds = [j for j in jobs["jobs"] if j["name"].startswith(("build (", "macos-build ("))]
    failed = [j for j in builds if j["conclusion"] != "success"]
    require(len(builds) == 5 and len(failed) == 1 and failed[0]["conclusion"] == "failure"
            and failed[0]["name"].startswith(f"build (ubuntu-22.04, {TARGET},")
            and [s["name"] for s in failed[0]["steps"] if s["conclusion"] == "failure"]
            == ["Smoke test desktop startup"], "Expected only Linux x64 startup to have failed")
    draft = release.draft(args)
    return {"repository": args.repository, "tag": args.tag, "source_sha": args.source_sha,
            "failed_run": args.fragments_run_id, "release_id": draft["id"],
            "assets": release.asset_snapshot(draft)}


def installers(tag):
    version = normalize_tag(tag)
    return {"appimage": f"Tyde_{version}_amd64.AppImage", "deb": f"Tyde_{version}_amd64.deb",
            "rpm": f"Tyde-{version}-1.x86_64.rpm"}


def validate(args, context):
    require("tyde-update.json" not in context["assets"], "Draft already has a manifest")
    output = args.retained / "output"
    names = installers(args.tag)
    fragment = json.loads((output / FRAGMENT).read_text())
    entries = fragment["platforms"]
    require(fragment["version"] == normalize_tag(args.tag)
            and set(entries) == {"linux-x86_64", *(f"linux-x86_64-{key}" for key in names)}
            and entries["linux-x86_64"] == entries["linux-x86_64-appimage"], "Invalid Linux update fragment")
    assets = {SERVER: output / SERVER}
    for kind, name in names.items():
        package = output / "artifacts" / name
        entry = entries[f"linux-x86_64-{kind}"]
        require(entry["url"] == f"https://github.com/{args.repository}/releases/download/{args.tag}/{name}",
                "Linux updater URL mismatch")
        release.verify_update(args.source / "frontend/tauri-shell/tauri.conf.json", package, entry["signature"])
        assets[name] = package
        if kind != "rpm":
            checksum = output / (name + ".sha256")
            value, filename = checksum.read_text().split()
            require(value == release.digest(package) and Path(filename).name == name, "Wrong Linux checksum")
            assets[checksum.name] = checksum
    with zipfile.ZipFile(assets[SERVER]) as archive:
        release.verify_archive_paths(archive)
        require(archive.namelist() == ["tyde-server"] and archive.getinfo("tyde-server").file_size > 0
                and archive.getinfo("tyde-server").external_attr >> 16 & 0o111
                and archive.testzip() is None, "Invalid Linux server archive")
    release_tool.validate_release({"tag_name": args.tag, "draft": True, "prerelease": True,
                                   "assets": [{"name": n} for n in [*context["assets"], *assets, "tyde-update.json"]]},
                                  args.tag)
    return assets


def retain(args, context):
    require(context == json.loads((args.temp / "linux-inputs.json").read_text()), "Draft changed during build")
    report = json.loads((args.temp / "linux-evidence/renderer.json").read_text())
    verify_startup(report, args.source_sha, args.controller_sha)
    require(report["binary_sha256"] == release.digest(args.source / f"target/{TARGET}/release/tyde"),
            "Desktop differs from inspected binary")
    args.retained.mkdir()
    output = args.retained / "output"
    shutil.copytree(args.temp / "tyde-updates", output)
    shutil.copyfile(args.temp / SERVER, output / SERVER)
    for kind, name in installers(args.tag).items():
        if kind != "rpm":
            shutil.copyfile(args.source / f"target/{TARGET}/release/bundle/{kind}/{name}.sha256",
                            output / (name + ".sha256"))
    assets = validate(args, context)
    files = [*assets.values(), output / FRAGMENT]
    release.save(args.retained / "receipt.json", {
        "context": context, "checkpoint_run_id": os.environ["GITHUB_RUN_ID"],
        "controller_sha": args.controller_sha, "evidence": report,
        "outputs": {str(p.relative_to(args.retained)): release.digest(p) for p in files},
    })


def upload(args, release_id, path):
    # Address the pinned draft, not a fresh tag lookup. No redirects, retries,
    # replacement or token in argv. GitHub rejects duplicate filenames.
    url = f"https://uploads.github.com/repos/{args.repository}/releases/{release_id}/assets?name={path.name}"
    result = subprocess.run([
        "curl", "--disable", "--silent", "--request", "POST", "--header", "@-",
        "--header", "Content-Type: application/octet-stream", "--upload-file", path,
        "--output", os.devnull, "--write-out", "%{http_code}", url,
    ], input=f"Authorization: Bearer {os.environ['GH_TOKEN']}\n", capture_output=True, text=True)
    require(result.returncode == 0 and result.stdout == "201", "Pinned draft upload failed")


def recover(args, context):
    run_id = os.environ["CHECKPOINT_RUN"]
    require(re.fullmatch(r"[1-9][0-9]*", run_id), "Expected explicit diagnostic run ID")
    inventory = release.api(args, f"actions/runs/{run_id}/artifacts?per_page=100")
    matches = [a for a in inventory["artifacts"] if a["name"] == "linux-x64-checkpoint"]
    require(len(matches) == 1 and inventory["total_count"] == len(inventory["artifacts"]),
            "Missing or ambiguous Linux checkpoint")
    controller = matches[0]["workflow_run"]["head_sha"]
    run(args, run_id, "Linux diagnostic", controller, "success")
    metadata = release.download(args, matches[0]["id"], run_id, args.retained)
    receipt = json.loads((args.retained / "receipt.json").read_text())
    require(metadata["name"] == "linux-x64-checkpoint" and metadata["workflow_run"]["head_sha"] == controller
            and receipt["controller_sha"] == controller and receipt["checkpoint_run_id"] == run_id,
            "Linux checkpoint provenance mismatch")
    original = receipt["context"]
    verify_startup(receipt["evidence"], args.source_sha, controller)
    release.verify_files(args.retained, receipt["outputs"])
    assets = validate(args, original)
    expected = {f"output/{FRAGMENT}"} | {str(p.relative_to(args.retained)) for p in assets.values()}
    require(set(receipt["outputs"]) == expected, "Linux checkpoint file set mismatch")
    # An interrupted upload can only be resumed with identical bytes.
    existing = context["assets"].copy()
    for name, path in assets.items():
        if name in existing:
            require(existing.pop(name)["digest"] == "sha256:" + release.digest(path),
                    "Existing Linux asset differs from checkpoint")
    require({**context, "assets": existing} == original, "Original draft or other platform assets changed")
    assembly = release.assemble_fragments(
        args, receipt, {}, {"run_id": run_id, "artifact_id": metadata["id"]},
        upload_manifest=False, pending_assets=assets)
    for name, verified in assembly["assets"].items():
        if name not in assets:
            require(existing[name]["id"] == verified["asset_id"]
                    and existing[name]["digest"] == "sha256:" + verified["sha256"],
                    "Original updater changed during preflight")
    assets["tyde-update.json"] = args.retained / "tyde-update.json"
    expected = context["assets"].copy()
    for name, path in assets.items():
        if name in expected:
            continue
        digest = "sha256:" + release.digest(path)
        current = release.draft(args)
        require(current["id"] == original["release_id"] and release.asset_snapshot(current) == expected,
                "Pinned draft changed before upload")
        upload(args, original["release_id"], path)
        current = release.release_by_id(args, original["release_id"])
        snapshot = release.asset_snapshot(current)
        added = snapshot.pop(name, None)
        require(snapshot == expected and added and added["digest"] == digest and added["size"] == path.stat().st_size,
                "Draft upload verification failed")
        expected[name] = added
    release_tool.validate_release(current, args.tag)
    print("Verified five-platform manifest uploaded to draft; no deployment or publication")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("operation", choices=["verify", "retain", "recover"])
    args = parser.parse_args()
    args.repository = os.environ["GITHUB_REPOSITORY"]
    args.tag = os.environ["RELEASE_TAG"]
    args.source = Path.cwd()
    args.source_sha = os.environ["SOURCE_SHA"]
    args.controller_sha = os.environ["GITHUB_SHA"]
    args.target = TARGET
    args.git_events = []
    args.source_state = release.SourceState.FROZEN.value
    args.fragments_run_id = os.environ["FAILED_RUN"]
    args.temp = Path(os.environ["RUNNER_TEMP"])
    args.retained = args.temp / "linux-checkpoint"
    context = verify(args)
    if args.operation == "verify":
        release.save(args.temp / "linux-inputs.json", context)
    elif args.operation == "retain":
        retain(args, context)
    else:
        recover(args, context)


if __name__ == "__main__":
    main()
