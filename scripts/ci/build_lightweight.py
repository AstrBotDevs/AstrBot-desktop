"""Build a lightweight Desktop installer and its content-addressed runtime archive."""

from __future__ import annotations

import argparse
import gzip
import hashlib
import json
import os
import platform
import subprocess
import tarfile
import tempfile
from pathlib import Path
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parents[2]
RESOURCES = ROOT / "resources"
ARCHIVES = RESOURCES / "lightweight"
PATCH = ROOT / "patches" / "astrbot-desktop-onboarding.patch"
CORE_REPO = "https://github.com/AstrBotDevs/AstrBot.git"
CORE_COMMIT = "b6d27119f9ebc5bce333098a69a215c7edd630c6"
BUNDLES = {
    "Windows": ["nsis"],
    "Darwin": ["app", "dmg"],
    "Linux": ["deb", "rpm", "appimage"],
}
TARGETS = {"Windows": "windows", "Darwin": "macos", "Linux": "linux"}


def run(*args: str, cwd: Path = ROOT, env: dict[str, str] | None = None) -> None:
    subprocess.run(
        args, cwd=cwd, env=env, check=True, shell=os.name == "nt" and args[0] == "pnpm"
    )


def commit_checkout(checkout: Path, date: str, message: str) -> None:
    env = dict(os.environ, GIT_AUTHOR_DATE=date, GIT_COMMITTER_DATE=date)
    run(
        "git",
        "-c", "user.name=AstrBot Desktop",
        "-c", "user.email=desktop@astrbot.app",
        "-c", "commit.gpgSign=false",
        "-c", f"core.hooksPath={checkout / '.git' / 'hooks'}",
        "commit", "--quiet", "-m", message,
        cwd=checkout, env=env,
    )


def commit_date(checkout: Path, commit: str) -> str:
    return subprocess.check_output(
        ["git", "show", "-s", "--format=%aI", commit], cwd=checkout, text=True
    ).strip()


def prepare() -> None:
    vendor = ROOT / "vendor"
    vendor.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="desktop-product-", dir=vendor) as staging:
        checkout = Path(staging) / "AstrBot"
        source = os.environ.get("ASTRBOT_DESKTOP_PRODUCT_SOURCE")
        if source:
            checkout.mkdir()
            archive_path = Path(staging) / "source.tar"
            run("git", "archive", "--output", str(archive_path), CORE_COMMIT, cwd=Path(source))
            with tarfile.open(archive_path) as archive:
                archive.extractall(checkout, filter="data")
            run("git", "init", cwd=checkout)
            run("git", "config", "core.autocrlf", "false", cwd=checkout)
            run("git", "add", "-A", cwd=checkout)
            date = commit_date(Path(source), CORE_COMMIT)
            commit_checkout(checkout, date, f"Import AstrBot {CORE_COMMIT}")
        else:
            run(
                "git", "clone", "--filter=blob:none", "--no-checkout", "--depth=1",
                CORE_REPO, str(checkout),
            )
            head = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=checkout, text=True
            ).strip()
            if head != CORE_COMMIT:
                run("git", "fetch", "--depth=1", "origin", CORE_COMMIT, cwd=checkout)
            run("git", "config", "core.autocrlf", "false", cwd=checkout)
            run("git", "checkout", "--detach", CORE_COMMIT, cwd=checkout)
            date = commit_date(checkout, CORE_COMMIT)

        run("git", "apply", "--index", str(PATCH), cwd=checkout)
        commit_checkout(checkout, date, "Apply the Desktop onboarding integration")
        run(
            "pnpm", "run", "prepare:resources", env=dict(
                os.environ, ASTRBOT_SOURCE_DIR=str(checkout), ASTRBOT_SOURCE_GIT_REF=CORE_COMMIT,
            ),
        )


def sha256(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def build_archive(
    resources: Path, output: Path, target: str, architecture: str, base_urls: list[str]
) -> tuple[Path, dict]:
    output.mkdir(parents=True, exist_ok=True)
    manifest_hash = sha256(resources / "backend" / "runtime-manifest.json")
    with tempfile.TemporaryDirectory(dir=output) as staging:
        archive_path = Path(staging) / "runtime.tar.gz"
        unpacked_size = 0
        with archive_path.open("wb") as file, gzip.GzipFile(
            filename="", mode="wb", fileobj=file, compresslevel=6, mtime=0
        ) as compressed, tarfile.open(fileobj=compressed, mode="w|", format=tarfile.PAX_FORMAT, dereference=True) as archive:
            for resource_dir in ("backend", "webui"):
                directory = resources / resource_dir
                for path in [directory, *sorted(directory.rglob("*"))]:
                    if path.is_symlink() or not (path.is_file() or path.is_dir()):
                        raise ValueError(f"Runtime resources must be regular files or directories: {path}")
                    meta = archive.gettarinfo(str(path), path.relative_to(resources).as_posix())
                    meta.uid = meta.gid = meta.mtime = 0
                    meta.uname = meta.gname = ""
                    if meta.isfile():
                        unpacked_size += meta.size
                        with path.open("rb") as content:
                            archive.addfile(meta, content)
                    else:
                        archive.addfile(meta)
        digest = sha256(archive_path)
        archive_name = f"AstrBot-runtime-{target}-{architecture}-{digest}.tar.gz"
        descriptor = {
            "sha256": digest,
            "manifestSha256": manifest_hash,
            "size": archive_path.stat().st_size,
            "unpackedSize": unpacked_size,
            "urls": [f"{base.rstrip('/')}/{archive_name}" for base in base_urls],
        }
        destination = output / archive_name
        archive_path.replace(destination)
    return destination, descriptor


def bundle(base_urls: list[str], bundles: list[str]) -> None:
    system = platform.system()
    target = TARGETS[system]
    machine = platform.machine().lower()
    if machine in ("amd64", "x86_64"):
        architecture = "x64"
    elif machine in ("aarch64", "arm64"):
        architecture = "arm64"
    else:
        raise ValueError(f"Unsupported Desktop architecture: {machine}")

    archive, descriptor = build_archive(RESOURCES, ARCHIVES, target, architecture, base_urls)
    (ARCHIVES / "runtime.json").write_text(json.dumps(descriptor, indent=2) + "\n", encoding="utf-8")
    print(f"Prepared {archive.name} ({descriptor['size'] / 1_000_000:.1f} MB)", flush=True)
    run(
        "pnpm", "exec", "tauri", "build", "--config", "src-tauri/tauri.lightweight.conf.json",
        "--bundles", ",".join(bundles or BUNDLES[system]),
        env=dict(os.environ, ASTRBOT_DESKTOP_LIGHTWEIGHT="1"),
    )


def is_download_origin(value: str) -> bool:
    url = urlsplit(value)
    return (
        bool(url.hostname)
        and url.username is None
        and url.password is None
        and not url.query
        and not url.fragment
        and (url.scheme == "https" or (url.scheme == "http" and url.hostname in {"localhost", "127.0.0.1", "::1"}))
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stage", nargs="?", choices=("all", "prepare", "bundle"), default="all")
    parser.add_argument("--runtime-base-url", action="append", default=[])
    parser.add_argument(
        "--bundles", action="append", default=[],
        choices=sorted({bundle for bundles in BUNDLES.values() for bundle in bundles}),
    )
    args = parser.parse_args()
    if args.stage != "prepare" and (
        not args.runtime_base_url or not all(is_download_origin(url) for url in args.runtime_base_url)
    ):
        parser.error("provide at least one HTTPS --runtime-base-url or a loopback HTTP development URL")
    if args.stage != "bundle":
        prepare()
    if args.stage != "prepare":
        bundle(args.runtime_base_url, args.bundles)


if __name__ == "__main__":
    main()
