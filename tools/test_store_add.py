#!/usr/bin/env python3
"""Unit tests for tools/store-add.py using temporary directories and stubbed signing."""

from __future__ import annotations

import base64
import copy
import gc
import hashlib
import importlib.util
import io
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import warnings
import zipfile
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

try:  # POSIX only: the lock test holds the store directory's lock itself.
    import fcntl
except ImportError:  # pragma: no cover - Windows
    fcntl = None

TOOLS_DIR = Path(__file__).resolve().parent
REPO_ROOT = TOOLS_DIR.parent
DESIGN_RS = REPO_ROOT / "crates" / "core" / "src" / "design.rs"
STORE_CATALOG_RS = REPO_ROOT / "crates" / "engine" / "src" / "store_catalog.rs"
_REAL_SUBPROCESS_RUN = subprocess.run

_SPEC = importlib.util.spec_from_file_location("store_add", TOOLS_DIR / "store-add.py")
assert _SPEC and _SPEC.loader
store_add = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(store_add)

PNG_BYTES = (
    b"\x89PNG\r\n\x1a\n"
    b"\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15c4"
    b"\x00\x00\x00\rIDATx\xdac\xfc\xff\xff?\x00\x05\xfe\x02\xfe\xdc\xccY\xe7"
    b"\x00\x00\x00\x00IEND\xaeB`\x82"
)


def _sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _base_catalog(generated_at: int = 1_796_218_426_784) -> dict:
    return {
        "version": 1,
        "generated_at": generated_at,
        "creators": [
            {
                "id": "ferrocast",
                "name": "Ferrocast",
                "handle": "@ferrocast",
                "bio": "Official Ferrocast overlay themes, alerts and widgets.",
                "verified": True,
                "links": {
                    "website": "https://ferrocast.clearcraftlabs.com/",
                    "github": "https://github.com/ArshPunisher",
                },
            }
        ],
        "items": [],
    }


def _make_ferrodesign_bytes(
    *,
    design_id: str = "aurora-theme",
    kind: str = "theme",
    manifest_kind: str = "theme",
    built_in: bool = False,
    branded: bool = False,
    extra_entries: dict[str, bytes] | None = None,
    css: str = "",
) -> bytes:
    buf = io.BytesIO()
    design = {
        "schema": 1,
        "id": design_id,
        "name": "Aurora Test",
        "description": "Balanced cyan stream theme",
        "tags": {"style": "tech", "motion": "smooth"},
        "pro": False,
        "built_in": built_in,
        "branded": branded,
        "origin": {"type": "import", "from": "Studio"},
        "kind": kind,
        "content": {
            "scenes": [
                {
                    "key": "in_game",
                    "name": "In game",
                    "width": 1920,
                    "height": 1080,
                    "background": "#0a0b0d",
                    "layers": [
                        {
                            "id": "bg",
                            "kind": "layer",
                            "x": 0,
                            "y": 0,
                            "w": 1920,
                            "h": 1080,
                            "config": {"type": "shape", "shape": "rect", "fill": "#101216", "css": css},
                        }
                    ],
                }
            ]
        },
    }
    manifest = {
        "format": "ferrodesign",
        "version": 1,
        "app_version": "4.0.0",
        "created_at": 1_796_000_000_000,
        "name": "Aurora Test",
        "kind": manifest_kind,
        "designs": 1,
        "files": {},
    }
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        if extra_entries is None or "manifest.json" not in extra_entries:
            zf.writestr("manifest.json", json.dumps(manifest))
        zf.writestr("designs/1.json", json.dumps(design))
        if extra_entries:
            for name, raw in extra_entries.items():
                zf.writestr(name, raw)
    return buf.getvalue()


def _make_ferroalert_bytes(
    *,
    bundle_id: str = "arcade-ticker",
    name: str = "Arcade Ticker",
    events: list[str] | None = None,
    html: str = '<div class="card"><b>{name}</b><span style="color: #33d4ff">{badge_text}</span></div>',
    css: str = ".card { color: #eef0f4; }",
    duration_ms: int = 6000,
    volume: int = 75,
    weight: int = 1,
) -> bytes:
    bundle = {
        "schema": 1,
        "id": bundle_id,
        "name": name,
        "events": events if events is not None else ["follow"],
        "variations": [
            {
                "id": "default",
                "name": "Default",
                "condition": None,
                "priority": 0,
                "weight": weight,
                "title": "{name} joined!",
                "body": "{message}",
                "image": None,
                "sound": None,
                "volume": volume,
                "duration_ms": duration_ms,
                "tts": False,
                "layout": "stack",
                "css": css,
                "anim": {
                    "enter": "fade",
                    "exit": "fade",
                    "text": "none",
                    "in_ms": 400,
                    "out_ms": 350,
                    "text_delay_ms": 150,
                },
                "custom_enabled": True,
                "html": html,
                "fields": [
                    {"key": "badge_text", "label": "Badge", "type": "text", "default": "NEW"},
                ],
                "field_values": {"badge_text": "SUB"},
            }
        ],
    }
    return json.dumps(bundle).encode("utf-8")


def _rust_const(path: Path, name: str, seen: tuple[str, ...] = ()) -> int:
    """The value of `const NAME: <int type> = <expr>;` in a Rust file, read from its source."""
    src = path.read_text("utf-8")
    m = re.search(rf"(?:pub(?:\([a-z]+\))?\s+)?const\s+{name}\s*:\s*[iu](?:\d+|size)\s*=\s*([^;]+);", src)
    if m is None:
        raise AssertionError(f"constant {name} not found in {path}")
    expr = re.sub(r"\s+as\s+[iu](?:\d+|size)", "", m.group(1).strip())
    total = 1
    for part in expr.split("*"):
        part = part.strip()
        if part.replace("_", "").isdigit():
            total *= int(part.replace("_", ""))
        elif part.startswith("designfile::"):
            total *= _rust_const(REPO_ROOT / "crates" / "store" / "src" / "designfile.rs", part.split("::")[1])
        elif part in seen:
            raise AssertionError(f"constant {name} refers to itself")
        else:
            # `use ... as` renames: `MAX_ZIP as MAX_PLUGIN_ZIP` in store_catalog.rs.
            alias = re.search(rf"\b(\w+)\s+as\s+{part}\b", src)
            real = alias.group(1) if alias else part
            home = REPO_ROOT / "crates" / "engine" / "src" / ("plugins.rs" if real == "MAX_ZIP" else path.name)
            total *= _rust_const(home, real, seen + (name,))
    return total


def _rust_const_any(paths: tuple[Path, ...], name: str) -> int:
    for path in paths:
        try:
            return _rust_const(path, name)
        except AssertionError:
            continue
    raise AssertionError(f"constant {name} not found in {', '.join(str(p) for p in paths)}")


@unittest.skipUnless(STORE_CATALOG_RS.is_file() and DESIGN_RS.is_file(), "Ferrocast Rust repo not present")
class StoreAddBoundsTest(unittest.TestCase):
    def test_bounds_match_store_catalog_rs(self) -> None:
        rs = STORE_CATALOG_RS.read_text("utf-8")
        design_rs = DESIGN_RS.read_text("utf-8")
        const_shared = lambda name: _rust_const_any((DESIGN_RS, STORE_CATALOG_RS), name)  # noqa: E731
        const_catalog = lambda name: _rust_const(STORE_CATALOG_RS, name)  # noqa: E731

        self.assertEqual(store_add.MAX_CATALOG_BYTES, const_shared("MAX_CATALOG_BYTES"))
        self.assertEqual(store_add.MAX_SIG_BYTES, const_shared("MAX_SIG_BYTES"))
        self.assertEqual(store_add.MAX_CREATORS, const_shared("MAX_CREATORS"))
        self.assertEqual(store_add.MAX_ITEMS, const_shared("MAX_ITEMS"))
        self.assertEqual(store_add.MAX_PULLED, const_shared("MAX_ITEMS"))
        self.assertEqual(store_add.MAX_DESIGN_PACKAGE_BYTES, const_catalog("MAX_DESIGN_PACKAGE_BYTES"))
        self.assertEqual(store_add.MAX_ALERT_PACKAGE_BYTES, const_catalog("MAX_ALERT_PACKAGE_BYTES"))
        self.assertEqual(store_add.MAX_PLUGIN_PACKAGE_BYTES, const_catalog("MAX_PLUGIN_PACKAGE_BYTES"))
        self.assertEqual(store_add.MAX_ASSET_BYTES, const_catalog("MAX_ASSET_BYTES"))
        if re.search(r"\bconst\s+MAX_ABILITIES\b", design_rs):
            self.assertEqual(store_add.MAX_ABILITIES_PER_ITEM, _rust_const(DESIGN_RS, "MAX_ABILITIES"))
        if ".take(64)" in rs:
            self.assertEqual(store_add.MAX_REVOKED_KEYS, 64)
        self.assertIn("if item.tags.len() > 8", rs)
        self.assertEqual(store_add.MAX_TAGS_PER_ITEM, 8)
        self.assertIn("if item.assets.len() > 16", rs)
        self.assertEqual(store_add.MAX_ASSETS_PER_ITEM, 16)

    def test_the_two_indirect_limits_come_from_their_rust_definitions(self) -> None:
        # MAX_DESIGN_PACKAGE_BYTES is `designfile::MAX_FILE`, MAX_PLUGIN_PACKAGE_BYTES is
        # `plugins::MAX_ZIP`: read both where they are defined, not copied here as numbers.
        max_file = _rust_const(REPO_ROOT / "crates" / "store" / "src" / "designfile.rs", "MAX_FILE")
        max_zip = _rust_const(REPO_ROOT / "crates" / "engine" / "src" / "plugins.rs", "MAX_ZIP")
        self.assertEqual(store_add.MAX_DESIGN_PACKAGE_BYTES, max_file)
        self.assertEqual(store_add.MAX_PLUGIN_PACKAGE_BYTES, max_zip)
        self.assertGreater(max_file, max_zip)

    def test_design_schema_graphic_ids_and_keys_match_rust(self) -> None:
        design_rs = DESIGN_RS.read_text("utf-8")
        max_schema = _rust_const(DESIGN_RS, "MAX_SCHEMA")
        self.assertEqual(store_add.MAX_DESIGN_SCHEMA, max_schema)
        self.assertEqual(store_add.MAX_DESIGN_SCHEMA, 6)

        m_gfx = re.search(r"pub const GRAPHIC_IDS:\s*\[&str;\s*\d+\]\s*=\s*\[([^\]]+)\];", design_rs)
        self.assertIsNotNone(m_gfx)
        rust_graphics = tuple(re.findall(r'"([^"]+)"', m_gfx.group(1)))
        self.assertEqual(store_add.GRAPHIC_IDS, rust_graphics)

        m_def = re.search(r'pub const DEFAULT_ALERT:\s*&str\s*=\s*"([^"]+)";', design_rs)
        self.assertIsNotNone(m_def)
        self.assertEqual(store_add.DEFAULT_ALERT_ID, m_def.group(1))

        rs = STORE_CATALOG_RS.read_text("utf-8")
        m_key = re.search(r'pub const STORE_CATALOG_KEY:\s*&str\s*=\s*"([^"]+)";', design_rs)
        if m_key is None:
            m_key = re.search(r'pub const STORE_CATALOG_KEY:\s*&str\s*=\s*"([^"]+)";', rs)
        self.assertIsNotNone(m_key)
        self.assertIn(m_key.group(1), store_add.DEFAULT_PUBLIC_KEYS)

        m_backup = re.search(r'pub const STORE_CATALOG_BACKUP_KEY:\s*&str\s*=\s*"([^"]*)";', design_rs)
        if m_backup is None:
            m_backup = re.search(r'pub const STORE_CATALOG_BACKUP_KEY:\s*&str\s*=\s*"([^"]*)";', rs)
        self.assertIsNotNone(m_backup)
        self.assertTrue(m_backup.group(1).strip())
        self.assertEqual(store_add.STORE_CATALOG_BACKUP_KEY, m_backup.group(1).strip())
        self.assertIn(m_backup.group(1).strip(), store_add.DEFAULT_PUBLIC_KEYS)
        self.assertNotEqual(store_add.STORE_CATALOG_KEY, store_add.STORE_CATALOG_BACKUP_KEY)

        self.assertEqual(store_add.WARN_CATALOG_BYTES, int(1.5 * 1024 * 1024))
        self.assertLess(store_add.WARN_CATALOG_BYTES, store_add.MAX_CATALOG_BYTES)


class StoreAddWorkflowTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.repo = self.root / "ferrocast-store"
        self.repo.mkdir()
        self.key = self.root / "catalog.key"
        self.key.write_text("dummy-secret-key", encoding="utf-8")
        (self.repo / "store-catalog.json").write_text(
            json.dumps(_base_catalog(), indent=2) + "\n", encoding="utf-8"
        )
        self.src = self.root / "inputs"
        self.src.mkdir()

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _run_cli(self, argv: list[str], *, stub_sign: bool = True) -> tuple[int, str, str, list[dict]]:
        calls: list[dict] = []

        def fake_sign(cmd, cwd=None, env=None, **_kwargs):
            calls.append({"cmd": cmd, "cwd": cwd, "env": env})
            sig_file = Path(cwd) / "store-catalog.json.sig"
            sig_file.write_text("dW50cnVzdGVkIGNvbW1lbnQ6IGZpbGU6c3RvcmUtY2F0YWxvZy5qc29uCg==\n", encoding="utf-8")
            return subprocess.CompletedProcess(cmd, 0)

        out, err = io.StringIO(), io.StringIO()
        patcher = mock.patch.object(store_add.subprocess, "run", side_effect=fake_sign) if stub_sign else None
        if patcher:
            patcher.start()
        try:
            with redirect_stdout(out), redirect_stderr(err):
                rc = store_add.main(argv)
        finally:
            if patcher:
                patcher.stop()
        return rc, out.getvalue(), err.getvalue(), calls

    def test_add_ferrodesign_copies_hashes_signs_and_prints_git(self) -> None:
        pack = self.src / "aurora.ferrodesign"
        pack_bytes = _make_ferrodesign_bytes()
        pack.write_bytes(pack_bytes)
        prev = self.src / "preview.png"
        prev.write_bytes(PNG_BYTES)

        with mock.patch.dict(os.environ, {"TAURI_SIGNING_PRIVATE_KEY_PASSWORD": "test-pw"}):
            rc, out, err, calls = self._run_cli(
                [
                    "add",
                    str(pack),
                    "--repo",
                    str(self.repo),
                    "--key",
                    str(self.key),
                    "--id",
                    "aurora-pulse",
                    "--title",
                    "Aurora Pulse",
                    "--summary",
                    "Obsidian and cyan stream pack.",
                    "--version",
                    "1.0.0",
                    "--tags",
                    "minimal,dark,scifi",
                    "--preview",
                    str(prev),
                    "--featured",
                    "--min-app-version",
                    "4.0.0",
                ]
            )

        self.assertEqual(rc, 0, err)
        self.assertEqual(err, "")
        self.assertEqual(len(calls), 1)
        self.assertEqual(
            calls[0]["cmd"],
            ["cargo", "tauri", "signer", "sign", "-f", str(self.key), "store-catalog.json"],
        )
        # The catalog is signed in a staging directory inside the store, under its final name,
        # and the staging directory is gone when the run ends.
        self.assertEqual(Path(calls[0]["cwd"]).resolve().parent, self.repo.resolve())
        self.assertFalse(Path(calls[0]["cwd"]).exists())
        self.assertEqual([p.name for p in self.repo.iterdir() if p.name.startswith(".store-add-")], [])
        self.assertIn(os.path.expanduser("~/.cargo/bin"), calls[0]["env"]["PATH"].split(os.pathsep))
        self.assertEqual(calls[0]["env"]["TAURI_SIGNING_PRIVATE_KEY_PASSWORD"], "test-pw")

        cat = json.loads((self.repo / "store-catalog.json").read_text("utf-8"))
        self.assertGreater(cat["generated_at"], 1_796_218_426_784)
        self.assertEqual(len(cat["items"]), 1)
        item = cat["items"][0]
        self.assertEqual(item["id"], "aurora-pulse")
        self.assertEqual(item["kind"], "theme")
        self.assertEqual(item["tags"], ["minimal", "dark", "scifi"])
        self.assertTrue(item["featured"])
        self.assertFalse(item["sandboxed"])
        self.assertEqual(item["min_app_version"], "4.0.0")
        self.assertEqual(item["package"]["format"], "ferrodesign")
        self.assertEqual(item["package"]["url"], "packages/aurora-pulse-1.0.0.ferrodesign")
        self.assertEqual(item["package"]["sha256"], _sha256(pack_bytes))
        self.assertEqual(item["package"]["size"], len(pack_bytes))
        self.assertTrue((self.repo / item["package"]["url"]).is_file())
        self.assertEqual(len(item["assets"]), 1)
        asset = item["assets"][0]
        self.assertEqual(asset["mime"], "image/png")
        self.assertEqual(asset["sha256"], _sha256(PNG_BYTES))
        self.assertEqual(asset["size"], len(PNG_BYTES))
        self.assertTrue((self.repo / asset["url"]).is_file())
        self.assertIn("git -C", out)
        self.assertIn("git -C " + str(self.repo) + " commit", out)
        self.assertIn("push", out)

    def test_add_ferroalert_defaults_sandboxed_and_allows_override(self) -> None:
        pack = self.src / "arcade.ferroalert"
        pack.write_bytes(_make_ferroalert_bytes())

        rc, _out, err, _ = self._run_cli(
            [
                "add",
                str(pack),
                "--repo",
                str(self.repo),
                "--key",
                str(self.key),
                "--id",
                "arcade-ticker-alert",
                "--title",
                "Arcade Ticker Alert",
                "--summary",
                "Sandboxed HTML follower alert.",
                "--version",
                "1.0.0",
                "--tags",
                "retro",
                "custom-html",
            ]
        )
        self.assertEqual(rc, 0, err)
        cat = json.loads((self.repo / "store-catalog.json").read_text("utf-8"))
        item = cat["items"][0]
        self.assertEqual(item["kind"], "alert")
        self.assertEqual(item["package"]["format"], "ferroalert")
        self.assertTrue(item["sandboxed"])
        self.assertEqual(item["alert_events"], ["follow"])

        # Explicit --no-sandboxed override works when needed on alert update.
        rc2, _out2, err2, _ = self._run_cli(
            [
                "add",
                str(pack),
                "--repo",
                str(self.repo),
                "--key",
                str(self.key),
                "--id",
                "arcade-ticker-alert",
                "--version",
                "1.0.1",
                "--no-sandboxed",
            ]
        )
        self.assertEqual(rc2, 0, err2)
        cat2 = json.loads((self.repo / "store-catalog.json").read_text("utf-8"))
        self.assertFalse(cat2["items"][0]["sandboxed"])

    def _add_pack(self, pack_id: str, title: str, previews: list[str]) -> None:
        pack = self.src / f"{pack_id}.ferrodesign"
        pack.write_bytes(_make_ferrodesign_bytes(design_id=pack_id))
        argv = [
            "add", str(pack), "--repo", str(self.repo), "--no-sign", "--id", pack_id, "--title", title,
            "--summary", f"{title} pack", "--version", "1.0.0",
        ]
        if previews:
            argv.append("--preview")
        for n, name in enumerate(previews):
            img = self.src / pack_id / name
            img.parent.mkdir(exist_ok=True)
            img.write_bytes(PNG_BYTES + bytes(n))  # distinct bytes: identical pictures are one file
            argv.append(str(img))
        rc, _, err, _ = self._run_cli(argv, stub_sign=False)
        self.assertEqual(rc, 0, err)

    def test_curate_features_packs_first_and_drops_named_previews_with_their_files(self) -> None:
        self._add_pack("alpha-pack", "Alpha Pack", ["landscape-start.png", "landscape-in_game.png"])
        self._add_pack("zed-pack", "Zed Pack", ["landscape-start.png"])
        before = json.loads((self.repo / "store-catalog.json").read_text("utf-8"))
        self.assertEqual([i["id"] for i in before["items"]], ["alpha-pack", "zed-pack"])

        rc, out, err, _ = self._run_cli(
            ["curate", "--repo", str(self.repo), "--no-sign", "--feature", "zed-pack",
             "--drop-asset", "alpha-pack:landscape-in_game.png"],
            stub_sign=False,
        )
        self.assertEqual(rc, 0, err)
        cat = json.loads((self.repo / "store-catalog.json").read_text("utf-8"))
        self.assertEqual([i["id"] for i in cat["items"]], ["zed-pack", "alpha-pack"], "featured first")
        self.assertTrue(cat["items"][0]["featured"] and not cat["items"][1]["featured"])
        alpha = next(i for i in cat["items"] if i["id"] == "alpha-pack")
        self.assertEqual([a["name"] for a in alpha["assets"]], ["landscape-start.png"])
        self.assertFalse((self.repo / "assets/alpha-pack-landscape-in_game.png").exists())
        self.assertTrue((self.repo / "assets/alpha-pack-landscape-start.png").is_file())
        self.assertGreater(cat["generated_at"], before["generated_at"])
        self.assertIn("landscape-in_game.png", out)

    def test_curate_refuses_unknown_ids_and_assets_and_changes_nothing(self) -> None:
        self._add_pack("alpha-pack", "Alpha Pack", ["landscape-start.png"])
        raw = (self.repo / "store-catalog.json").read_bytes()
        for argv in (
            ["--feature", "nope"],
            ["--drop-asset", "alpha-pack:missing.png"],
            ["--drop-asset", "alpha-pack"],
            [],
        ):
            rc, _, err, _ = self._run_cli(
                ["curate", "--repo", str(self.repo), "--no-sign", *argv], stub_sign=False
            )
            self.assertEqual(rc, 1, argv)
            self.assertIn("store-add:", err)
            self.assertEqual((self.repo / "store-catalog.json").read_bytes(), raw, argv)

    def test_update_and_remove_cleanup_files(self) -> None:
        p1 = self.src / "pack-v1.ferrodesign"
        p1.write_bytes(_make_ferrodesign_bytes(design_id="pack-v1"))
        p2 = self.src / "pack-v2.ferrodesign"
        p2.write_bytes(_make_ferrodesign_bytes(design_id="pack-v2"))
        img1 = self.src / "one.png"
        img1.write_bytes(PNG_BYTES)
        img2 = self.src / "two.png"
        img2.write_bytes(PNG_BYTES)

        rc, _, err, _ = self._run_cli(
            [
                "add",
                str(p1),
                "--repo",
                str(self.repo),
                "--no-sign",
                "--id",
                "clean-pack",
                "--title",
                "Clean Pack",
                "--summary",
                "First release",
                "--version",
                "1.0.0",
                "--preview",
                str(img1),
            ],
            stub_sign=False,
        )
        self.assertEqual(rc, 0, err)
        first_cat = json.loads((self.repo / "store-catalog.json").read_text("utf-8"))
        created_at = first_cat["items"][0]["created_at"]
        first_gen = first_cat["generated_at"]

        rc2, _, err2, _ = self._run_cli(
            [
                "add",
                str(p2),
                "--repo",
                str(self.repo),
                "--no-sign",
                "--id",
                "clean-pack",
                "--summary",
                "Second release",
                "--version",
                "1.1.0",
                "--preview",
                str(img2),
            ],
            stub_sign=False,
        )
        self.assertEqual(rc2, 0, err2)
        second_cat = json.loads((self.repo / "store-catalog.json").read_text("utf-8"))
        self.assertEqual(len(second_cat["items"]), 1)
        updated = second_cat["items"][0]
        self.assertEqual(updated["created_at"], created_at)
        self.assertGreater(second_cat["generated_at"], first_gen)
        self.assertFalse((self.repo / "packages/clean-pack-1.0.0.ferrodesign").exists())
        self.assertFalse((self.repo / "assets/clean-pack-one.png").exists())
        self.assertTrue((self.repo / "packages/clean-pack-1.1.0.ferrodesign").is_file())
        self.assertTrue((self.repo / "assets/clean-pack-two.png").is_file())

        # List command validates and prints without bumping/signing.
        rc_ls, out_ls, err_ls, calls_ls = self._run_cli(["list", "--repo", str(self.repo)])
        self.assertEqual(rc_ls, 0, err_ls)
        self.assertEqual(len(calls_ls), 0)
        self.assertIn("clean-pack v1.1.0", out_ls)

        # Remove command deletes files cleanly.
        rc_rm, out_rm, err_rm, calls_rm = self._run_cli(
            ["--repo", str(self.repo), "--key", str(self.key), "remove", "clean-pack"]
        )
        self.assertEqual(rc_rm, 0, err_rm)
        self.assertEqual(len(calls_rm), 1)
        self.assertFalse((self.repo / "packages/clean-pack-1.1.0.ferrodesign").exists())
        self.assertFalse((self.repo / "assets/clean-pack-two.png").exists())
        final_cat = json.loads((self.repo / "store-catalog.json").read_text("utf-8"))
        self.assertEqual(final_cat["items"], [])
        self.assertIn("removed clean-pack", out_rm)

    def test_add_and_remove_without_resource_warnings(self) -> None:
        design_pack = self.src / "clean-design.ferrodesign"
        design_pack.write_bytes(_make_ferrodesign_bytes(design_id="clean-design"))
        prev = self.src / "preview.png"
        prev.write_bytes(PNG_BYTES)
        alert_pack = self.src / "clean-alert.ferroalert"
        alert_pack.write_bytes(_make_ferroalert_bytes(bundle_id="clean-alert"))

        filters_before = warnings.filters[:]
        unraisable: list[str] = []
        orig_unraisablehook = sys.unraisablehook

        def record_unraisable(args: sys.UnraisableHookArgs) -> None:
            exc_name = getattr(args.exc_type, "__name__", repr(args.exc_type))
            unraisable.append(f"{exc_name}: {args.exc_value}")
            orig_unraisablehook(args)

        with warnings.catch_warnings():
            warnings.simplefilter("error", ResourceWarning)
            sys.unraisablehook = record_unraisable
            try:
                rc_add, _, err_add, calls_add = self._run_cli(
                    [
                        "add",
                        str(design_pack),
                        "--repo",
                        str(self.repo),
                        "--key",
                        str(self.key),
                        "--id",
                        "clean-design",
                        "--title",
                        "Clean Design",
                        "--summary",
                        "Resource-safe design pack.",
                        "--version",
                        "1.0.0",
                        "--tags",
                        "minimal,dark",
                        "--preview",
                        str(prev),
                    ]
                )
                self.assertEqual(rc_add, 0, err_add)
                self.assertEqual(err_add, "")
                self.assertEqual(len(calls_add), 1)
                self.assertTrue((self.repo / "packages/clean-design-1.0.0.ferrodesign").is_file())
                self.assertTrue((self.repo / "assets/clean-design-preview.png").is_file())

                rc_alert, _, err_alert, calls_alert = self._run_cli(
                    [
                        "add",
                        str(alert_pack),
                        "--repo",
                        str(self.repo),
                        "--key",
                        str(self.key),
                        "--id",
                        "clean-alert",
                        "--title",
                        "Clean Alert",
                        "--summary",
                        "Resource-safe alert bundle.",
                        "--version",
                        "1.0.0",
                        "--tags",
                        "retro",
                    ]
                )
                self.assertEqual(rc_alert, 0, err_alert)
                self.assertEqual(err_alert, "")
                self.assertEqual(len(calls_alert), 1)
                self.assertTrue((self.repo / "packages/clean-alert-1.0.0.ferroalert").is_file())

                rc_ls, out_ls, err_ls, calls_ls = self._run_cli(["list", "--repo", str(self.repo)])
                self.assertEqual(rc_ls, 0, err_ls)
                self.assertEqual(err_ls, "")
                self.assertEqual(calls_ls, [])
                self.assertIn("clean-design v1.0.0", out_ls)
                self.assertIn("clean-alert v1.0.0", out_ls)

                rc_rm1, out_rm1, err_rm1, calls_rm1 = self._run_cli(
                    ["--repo", str(self.repo), "--key", str(self.key), "remove", "clean-design"]
                )
                self.assertEqual(rc_rm1, 0, err_rm1)
                self.assertEqual(err_rm1, "")
                self.assertEqual(len(calls_rm1), 1)
                self.assertIn("removed clean-design", out_rm1)
                self.assertFalse((self.repo / "packages/clean-design-1.0.0.ferrodesign").exists())
                self.assertFalse((self.repo / "assets/clean-design-preview.png").exists())

                rc_rm2, out_rm2, err_rm2, calls_rm2 = self._run_cli(
                    ["--repo", str(self.repo), "--key", str(self.key), "remove", "clean-alert"]
                )
                self.assertEqual(rc_rm2, 0, err_rm2)
                self.assertEqual(err_rm2, "")
                self.assertEqual(len(calls_rm2), 1)
                self.assertIn("removed clean-alert", out_rm2)
                self.assertFalse((self.repo / "packages/clean-alert-1.0.0.ferroalert").exists())

                final_cat = json.loads((self.repo / "store-catalog.json").read_text("utf-8"))
                self.assertEqual(final_cat["items"], [])
                gc.collect()
            finally:
                sys.unraisablehook = orig_unraisablehook

        self.assertEqual(warnings.filters, filters_before)
        self.assertIs(sys.unraisablehook, orig_unraisablehook)
        self.assertEqual(unraisable, [])


class StoreAddValidationRefusalsTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.repo = self.root / "store"
        self.repo.mkdir()
        (self.repo / "store-catalog.json").write_text(
            json.dumps(_base_catalog(), indent=2) + "\n", encoding="utf-8"
        )
        self.src = self.root / "src"
        self.src.mkdir()

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _valid_item(self) -> tuple[dict, bytes]:
        pkg_bytes = _make_ferroalert_bytes(bundle_id="valid-alert")
        rel = "packages/valid-alert-1.0.0.ferroalert"
        dest = self.repo / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(pkg_bytes)
        item = {
            "id": "valid-alert",
            "kind": "alert",
            "title": "Valid Alert",
            "summary": "Clean sandboxed alert bundle.",
            "version": "1.0.0",
            "creator_id": "ferrocast",
            "tags": ["retro"],
            "license": "MIT",
            "sandboxed": True,
            "featured": False,
            "alert_events": ["follow"],
            "created_at": 1_796_218_426_784,
            "updated_at": 1_796_218_426_784,
            "package": {
                "format": "ferroalert",
                "url": rel,
                "sha256": _sha256(pkg_bytes),
                "size": len(pkg_bytes),
            },
            "assets": [],
            "stats": {"installs": 0, "rating_avg": 0.0, "rating_count": 0},
            "preview": {"palette": ["#101216", "#33d4ff", "#ffa424"], "style": "retro", "motion": "smooth"},
        }
        return item, pkg_bytes

    def _assert_invalid(self, cat: dict, needle: str, **kwargs) -> None:
        with self.assertRaises(store_add.ValidationError) as ctx:
            store_add.validate_catalog(cat, store_dir=str(self.repo), **kwargs)
        self.assertIn(needle.lower(), str(ctx.exception).lower())

    def test_refuses_bad_ids_versions_text_tags_license(self) -> None:
        item, _ = self._valid_item()

        bad_ids = ["ab", "BadUpper", "bad..dot", "-starts-dash"]
        for bid in bad_ids:
            cat = _base_catalog()
            bad = copy.deepcopy(item)
            bad["id"] = bid
            cat["items"].append(bad)
            self._assert_invalid(cat, "item id", verify_disk_files=False)

        dup = _base_catalog()
        dup["items"] = [copy.deepcopy(item), copy.deepcopy(item)]
        self._assert_invalid(dup, "duplicate item", verify_disk_files=False)

        for field, bad_val in [
            ("title", ""),
            ("title", "x" * 61),
            ("title", "<script>Title</script>"),
            ("summary", "bad\x07ctrl"),
            ("license", "x" * 41),
        ]:
            cat = _base_catalog()
            bad = copy.deepcopy(item)
            bad[field] = bad_val
            cat["items"].append(bad)
            self._assert_invalid(cat, field, verify_disk_files=False)

        for field in ("version", "min_app_version"):
            cat = _base_catalog()
            bad = copy.deepcopy(item)
            bad[field] = "v1.0.0"
            cat["items"].append(bad)
            self._assert_invalid(cat, field, verify_disk_files=False)

        # >8 tags or invalid tag format.
        cat = _base_catalog()
        bad = copy.deepcopy(item)
        bad["tags"] = [f"tag-{i}" for i in range(9)]
        cat["items"].append(bad)
        self._assert_invalid(cat, "tags", verify_disk_files=False)

        cat = _base_catalog()
        bad = copy.deepcopy(item)
        bad["tags"] = ["Bad_Tag"]
        cat["items"].append(bad)
        self._assert_invalid(cat, "bad tag", verify_disk_files=False)

    def test_refuses_unknown_creator_and_unsafe_creator_links(self) -> None:
        item, _ = self._valid_item()
        cat = _base_catalog()
        bad = copy.deepcopy(item)
        bad["creator_id"] = "ghost"
        cat["items"].append(bad)
        self._assert_invalid(cat, "unknown creator", verify_disk_files=False)

        for bad_url in [
            "http://example.com",
            "https://user:pw@github.com/a",
            "https://localhost/home",
            "https://127.0.0.1/home",
            "https://100.64.0.5/cgnat",
            "https://[::1]/v6",
            "https://[fd00::1]/ula",
        ]:
            cat = _base_catalog()
            cat["creators"][0]["links"]["website"] = bad_url
            self._assert_invalid(cat, "links.website")

        cat = _base_catalog()
        cat["creators"][0]["handle"] = "no-at-sign"
        self._assert_invalid(cat, "creator.handle")

    def test_refuses_bad_urls_hashes_sizes_assets_mime_and_pairing(self) -> None:
        item, _ = self._valid_item()

        for bad_url in [
            "https://evil.example.com/pkg.ferroalert",
            "https://user@github.com/a/b",
            "/etc/passwd",
            "packages/../escape.ferroalert",
            r"packages\win.ferroalert",
        ]:
            cat = _base_catalog()
            bad = copy.deepcopy(item)
            bad["package"]["url"] = bad_url
            cat["items"].append(bad)
            self._assert_invalid(cat, "package.url", verify_disk_files=False)

        cat = _base_catalog()
        bad = copy.deepcopy(item)
        bad["kind"] = "theme"
        cat["items"].append(bad)
        self._assert_invalid(cat, "cannot use package format", verify_disk_files=False)

        cat = _base_catalog()
        bad = copy.deepcopy(item)
        bad["package"]["sha256"] = "A" * 64
        cat["items"].append(bad)
        self._assert_invalid(cat, "package.sha256", verify_disk_files=False)

        cat = _base_catalog()
        bad = copy.deepcopy(item)
        bad["package"]["size"] = store_add.MAX_ALERT_PACKAGE_BYTES + 1
        cat["items"].append(bad)
        self._assert_invalid(cat, "package.size", verify_disk_files=False)

        # >16 companion assets.
        cat = _base_catalog()
        bad = copy.deepcopy(item)
        bad["assets"] = [
            {
                "name": f"img-{i}.png",
                "role": "preview",
                "url": f"assets/img-{i}.png",
                "sha256": _sha256(PNG_BYTES),
                "size": len(PNG_BYTES),
                "mime": "image/png",
            }
            for i in range(17)
        ]
        cat["items"].append(bad)
        self._assert_invalid(cat, "16 companion assets", verify_disk_files=False)

        # Disguised SVG uploaded as .png is refused before adding.
        evil_svg = self.src / "fake.png"
        evil_svg.write_bytes(b'<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>')
        alert_file = self.src / "ok.ferroalert"
        alert_file.write_bytes(_make_ferroalert_bytes())
        err = io.StringIO()
        with redirect_stderr(err):
            rc = store_add.main(
                [
                    "add",
                    str(alert_file),
                    "--repo",
                    str(self.repo),
                    "--no-sign",
                    "--id",
                    "bad-asset",
                    "--title",
                    "Bad Asset",
                    "--summary",
                    "Has disguised SVG",
                    "--version",
                    "1.0.0",
                    "--preview",
                    str(evil_svg),
                ]
            )
        self.assertEqual(rc, 1)
        self.assertIn("unsupported or disguised", err.getvalue().lower())

    def test_refuses_sandbox_violations_in_ferroalert_and_ferrodesign(self) -> None:
        for evil_name, html, css, reason in [
            ("script", '<script>fetch("https://evil.test")</script>', "", "can't use <script>"),
            ("event_handler", '<div onclick="alert(1)">{name}</div>', "", 'can\'t use "onclick" attribute'),
            ("css_import", "<div>{name}</div>", "@import url(https://evil.test/x.css);", "@import isn't allowed"),
            (
                "css_escape",
                "<div>{name}</div>",
                r"div{background:u\72l(https://evil.test/p.gif)}",
                "url() can only use data:image/... pictures; files from the internet aren't allowed",
            ),
            (
                "css_unclosed_comment",
                "<div>{name}</div>",
                "div{color:red/* unclosed}",
                "Custom CSS can't contain comments (/* */) or backslashes. Remove them and try again.",
            ),
            ("unknown_token", "<div>{secret_token}</div>", "", "unknown template token '{secret_token}'"),
        ]:
            bad_alert = self.src / f"{evil_name}.ferroalert"
            bad_alert.write_bytes(_make_ferroalert_bytes(html=html, css=css))
            err = io.StringIO()
            with redirect_stderr(err):
                rc = store_add.main(
                    [
                        "add",
                        str(bad_alert),
                        "--repo",
                        str(self.repo),
                        "--no-sign",
                        "--id",
                        "evil-alert",
                        "--title",
                        "Evil Alert",
                        "--summary",
                        "Must fail sandbox",
                        "--version",
                        "1.0.0",
                    ]
                )
            self.assertEqual(rc, 1, f"{evil_name} unexpectedly passed")
            self.assertIn(reason.lower(), err.getvalue().lower(), f"{evil_name}: wrong reason")

        # `.ferrodesign` with risky .js file is refused.
        evil_zip = self.src / "evil.ferrodesign"
        evil_zip.write_bytes(_make_ferrodesign_bytes(extra_entries={"payload.js": b"alert(1)"}))
        err = io.StringIO()
        with redirect_stderr(err):
            rc = store_add.main(
                [
                    "add",
                    str(evil_zip),
                    "--repo",
                    str(self.repo),
                    "--no-sign",
                    "--id",
                    "evil-theme",
                    "--title",
                    "Evil Theme",
                    "--summary",
                    "Has js",
                    "--version",
                    "1.0.0",
                ]
            )
        self.assertEqual(rc, 1)
        self.assertIn("forbidden file", err.getvalue().lower())

        # `preview.design` cannot set built_in or branded.
        item, _ = self._valid_item()
        cat = _base_catalog()
        bad = copy.deepcopy(item)
        bad["preview"]["design"] = {
            "schema": 1,
            "id": "built-in-test",
            "name": "Fake Builtin",
            "description": "",
            "tags": {"style": "tech", "motion": "smooth"},
            "built_in": True,
            "branded": True,
            "kind": "theme",
            "content": {},
        }
        cat["items"].append(bad)
        self._assert_invalid(cat, "built_in", verify_disk_files=False)

    def test_refuses_floor_rollback_bounds_and_missing_key(self) -> None:
        cat = _base_catalog(generated_at=1_000)
        self._assert_invalid(cat, "cannot go backwards", previous_generated_at=2_000)

        cat_creators = _base_catalog()
        c0 = cat_creators["creators"][0]
        cat_creators["creators"] = [{**c0, "id": f"creator-{i}"} for i in range(store_add.MAX_CREATORS + 1)]
        self._assert_invalid(cat_creators, "max is 500", verify_disk_files=False)

        item, _ = self._valid_item()
        cat_items = _base_catalog()
        cat_items["items"] = [{**copy.deepcopy(item), "id": f"item-{i}"} for i in range(store_add.MAX_ITEMS + 1)]
        self._assert_invalid(cat_items, "max is 1000", verify_disk_files=False)

        # Missing signing key must refuse plainly when --no-sign is not passed.
        alert_file = self.src / "ok-sign.ferroalert"
        alert_file.write_bytes(_make_ferroalert_bytes())
        err = io.StringIO()
        with redirect_stderr(err):
            rc = store_add.main(
                [
                    "add",
                    str(alert_file),
                    "--repo",
                    str(self.repo),
                    "--key",
                    str(self.root / "missing.key"),
                    "--id",
                    "good-alert",
                    "--title",
                    "Good Alert",
                    "--summary",
                    "Refuses without key",
                    "--version",
                    "1.0.0",
                ]
            )
        self.assertEqual(rc, 1)
        self.assertIn("no catalog key", err.getvalue().lower())
        untouched = json.loads((self.repo / "store-catalog.json").read_text("utf-8"))
        self.assertEqual(untouched["items"], [])


def _png(tag: bytes = b"") -> bytes:
    """A valid-looking PNG whose bytes differ with `tag` (the tool checks the signature bytes)."""
    return PNG_BYTES + tag


def _patch_zip_entry(data: bytes, name: str, change) -> bytes:
    src = zipfile.ZipFile(io.BytesIO(data))
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w", compression=zipfile.ZIP_DEFLATED) as dst:
        for info in src.infolist():
            raw = src.read(info)
            dst.writestr(info.filename, change(raw) if info.filename == name else raw)
    src.close()
    return out.getvalue()


class StoreBase(unittest.TestCase):
    """A throwaway store, a throwaway key file and helpers to run the tool on them."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.repo = self.root / "store"
        self.repo.mkdir()
        self.key = self.root / "catalog.key"
        self.key.write_text("dummy-secret-key", encoding="utf-8")
        (self.repo / "store-catalog.json").write_text(json.dumps(_base_catalog(), indent=2) + "\n", encoding="utf-8")
        self.src = self.root / "inputs"
        self.src.mkdir()
        self.sign_calls: list[dict] = []
        self.sign_ok = True

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _fake_sign(self, cmd, cwd=None, env=None, **kw):
        if cmd and cmd[0] == "git":
            return _REAL_SUBPROCESS_RUN(cmd, cwd=cwd, env=env, **kw)
        self.sign_calls.append({"cmd": cmd, "cwd": cwd})
        if not self.sign_ok:
            return subprocess.CompletedProcess(cmd, 1)
        (Path(cwd) / "store-catalog.json.sig").write_text("SIGNATURE-OF-CANDIDATE\n", encoding="utf-8")
        return subprocess.CompletedProcess(cmd, 0)

    def run_cli(self, argv: list[str], *, sign: bool = False) -> tuple[int, str, str]:
        """Runs the tool with `--repo` set. `sign=False` adds `--no-sign`; signing is stubbed."""
        full = list(argv)
        full[1:1] = ["--repo", str(self.repo)] if argv[0] != "remove" else []
        if argv[0] == "remove":
            full = ["--repo", str(self.repo), "--key", str(self.key)] + (["--no-sign"] if not sign else []) + argv
        else:
            full += ["--key", str(self.key)] + ([] if sign else ["--no-sign"])
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(store_add.subprocess, "run", side_effect=self._fake_sign):
            with redirect_stdout(out), redirect_stderr(err):
                rc = store_add.main(full)
        return rc, out.getvalue(), err.getvalue()

    def add(self, pack_name: str, item_id: str, version: str = "1.0.0", *extra: str, sign: bool = False, pack: bytes | None = None):
        path = self.src / pack_name
        path.write_bytes(pack if pack is not None else _make_ferrodesign_bytes(design_id=item_id))
        return self.run_cli(
            ["add", str(path), "--id", item_id, "--title", f"Title {item_id}", "--summary", "A summary.", "--version", version, *extra],
            sign=sign,
        )

    def catalog(self) -> dict:
        return json.loads((self.repo / "store-catalog.json").read_text("utf-8"))

    def snapshot(self) -> dict[str, bytes]:
        return {str(p.relative_to(self.repo)): p.read_bytes() for p in sorted(self.repo.rglob("*")) if p.is_file()}


class StoreAddTransactionTest(StoreBase):
    def test_failed_signing_keeps_the_published_catalog_and_a_retried_remove_works(self) -> None:
        png = self.src / "p.png"
        png.write_bytes(PNG_BYTES)
        rc, _, err = self.add("a.ferrodesign", "keep-me", "1.0.0", "--preview", str(png), sign=True)
        self.assertEqual(rc, 0, err)
        before = self.snapshot()
        self.assertIn("store-catalog.json.sig", before)

        self.sign_ok = False
        rc, _, err = self.run_cli(["remove", "keep-me"], sign=True)
        self.assertEqual(rc, 1)
        self.assertIn("signing failed", err)
        # Catalog, signature, package and asset are all as they were; no staging left behind.
        self.assertEqual(self.snapshot(), before)
        self.assertEqual([p.name for p in self.repo.iterdir() if p.name.startswith(".store-add-")], [])

        self.sign_ok = True
        rc, out, err = self.run_cli(["remove", "keep-me"], sign=True)
        self.assertEqual(rc, 0, err)
        self.assertEqual(self.catalog()["items"], [])
        self.assertFalse((self.repo / "packages/keep-me-1.0.0.ferrodesign").exists())
        self.assertEqual((self.repo / "store-catalog.json.sig").read_text("utf-8"), "SIGNATURE-OF-CANDIDATE\n")

    def test_failed_signing_on_add_changes_nothing(self) -> None:
        before = self.snapshot()
        self.sign_ok = False
        rc, _, err = self.add("a.ferrodesign", "new-one", "1.0.0", sign=True)
        self.assertEqual(rc, 1)
        self.assertIn("signing failed", err)
        self.assertEqual(self.snapshot(), before)
        self.assertFalse((self.repo / "packages").exists() and any((self.repo / "packages").iterdir()))

    def test_a_rollback_that_fails_keeps_the_backup_and_names_it(self) -> None:
        real_write = store_add._atomic_write

        def failing(dest, data):
            # The signature cannot be written, and the old catalog cannot be put back either.
            if str(dest).endswith(("store-catalog.json.sig", "store-catalog.json")):
                raise OSError("disk gone")
            return real_write(dest, data)

        with mock.patch.object(store_add, "_atomic_write", side_effect=failing):
            rc, _, err = self.add("a.ferrodesign", "half-done", "1.0.0", sign=True)
        self.assertEqual(rc, 1)
        self.assertIn("could not put everything back", err)
        kept = [p for p in self.repo.iterdir() if p.name.startswith(".store-add-")]
        self.assertEqual(len(kept), 1, "the staging folder with the backup is kept")
        self.assertIn(str(kept[0]), err)
        self.assertTrue((kept[0] / "backup").is_dir())

    def test_sign_signs_the_catalog_as_it_is_after_an_unsigned_add_or_remove(self) -> None:
        rc, out, err = self.add("a.ferrodesign", "later-signed", "1.0.0")
        self.assertEqual(rc, 0, err)
        self.assertIn("store-add.py sign", out)
        self.assertFalse((self.repo / "store-catalog.json.sig").exists())
        before = (self.repo / "store-catalog.json").read_bytes()
        pkg = self.repo / "packages/later-signed-1.0.0.ferrodesign"
        pkg_before = pkg.read_bytes()
        rc, out, err = self.run_cli(["sign"], sign=True)
        self.assertEqual(rc, 0, err)
        # The catalog and the package are untouched; only the signature is new.
        self.assertEqual((self.repo / "store-catalog.json").read_bytes(), before)
        self.assertEqual(pkg.read_bytes(), pkg_before)
        self.assertEqual((self.repo / "store-catalog.json.sig").read_text("utf-8"), "SIGNATURE-OF-CANDIDATE\n")
        self.assertEqual([p.name for p in self.repo.iterdir() if p.name.startswith(".store-add-")], [])
        # It also works after an unsigned remove, which cannot be repeated.
        rc, _, err = self.run_cli(["remove", "later-signed"])
        self.assertEqual(rc, 0, err)
        rc, _, err = self.run_cli(["sign"], sign=True)
        self.assertEqual(rc, 0, err)
        self.assertEqual(self.catalog()["items"], [])

    def test_sign_signs_the_bytes_it_validated_even_if_the_file_changes_meanwhile(self) -> None:
        rc, _, err = self.add("a.ferrodesign", "swap-during-validate", "1.0.0")
        self.assertEqual(rc, 0, err)
        cat_path = self.repo / "store-catalog.json"
        validated = cat_path.read_bytes()
        real_validate = store_add.validate_catalog
        signed: list[bytes] = []

        def validate_then_swap(*a, **k):
            real_validate(*a, **k)
            cat_path.write_bytes(validated.replace(b'"swap-during-validate"', b'"other-one-here-now"'))

        def sign_and_record(cmd, cwd=None, env=None, **_kw):
            signed.append((Path(cwd) / "store-catalog.json").read_bytes())
            return self._fake_sign(cmd, cwd=cwd, env=env)

        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(store_add, "validate_catalog", side_effect=validate_then_swap), \
                mock.patch.object(store_add.subprocess, "run", side_effect=sign_and_record), \
                redirect_stdout(out), redirect_stderr(err):
            rc = store_add.main(["sign", "--repo", str(self.repo), "--key", str(self.key)])
        # What was signed is what was validated, and the swap is noticed: no signature is published.
        self.assertEqual(signed, [validated])
        self.assertEqual(rc, 1)
        self.assertIn("changed while it was being signed", err.getvalue())
        self.assertFalse((self.repo / "store-catalog.json.sig").exists())

    def test_sign_refuses_without_a_key_or_with_no_sign(self) -> None:
        rc, _, err = self.run_cli(["sign"], sign=False)
        self.assertEqual(rc, 1)
        self.assertIn("leave out --no-sign", err)

    def test_the_signed_file_is_the_one_published_under_its_final_name(self) -> None:
        rc, _, err = self.add("a.ferrodesign", "signed-one", "1.0.0", sign=True)
        self.assertEqual(rc, 0, err)
        call = self.sign_calls[0]
        self.assertEqual(call["cmd"][-1], "store-catalog.json")
        self.assertEqual(Path(call["cwd"]).parent.resolve(), self.repo.resolve())
        self.assertTrue((self.repo / "store-catalog.json.sig").is_file())

    def test_a_failed_catalog_write_puts_every_file_back(self) -> None:
        for no_sign in (True, False):
            with self.subTest(no_sign=no_sign):
                self.tearDown()
                self.setUp()
                png = self.src / "p.png"
                png.write_bytes(PNG_BYTES)
                self.assertEqual(self.add("a.ferrodesign", "swap-me", "1.0.0", "--preview", str(png), sign=not no_sign)[0], 0)
                before = self.snapshot()
                real_replace = os.replace

                def failing(src, dst, *a, **k):
                    if str(dst).endswith("store-catalog.json") and ".store-add-" in str(src):
                        raise OSError("disk full")
                    return real_replace(src, dst, *a, **k)

                # Update to 1.1.0 with a new preview: old files must survive a failed write.
                png2 = self.src / "q.png"
                png2.write_bytes(_png(b"2"))
                with mock.patch.object(store_add.os, "replace", side_effect=failing):
                    rc, _, err = self.add("b.ferrodesign", "swap-me", "1.1.0", "--preview", str(png2), sign=not no_sign)
                self.assertEqual(rc, 1)
                self.assertIn("disk full", err)
                self.assertEqual(self.snapshot(), before)

                # A failed remove keeps its files too.
                with mock.patch.object(store_add.os, "replace", side_effect=failing):
                    rc, _, err = self.run_cli(["remove", "swap-me"], sign=not no_sign)
                self.assertEqual(rc, 1)
                self.assertEqual(self.snapshot(), before)
                self.assertTrue((self.repo / "packages/swap-me-1.0.0.ferrodesign").is_file())
                self.assertEqual(self.run_cli(["remove", "swap-me"], sign=not no_sign)[0], 0)

    def test_a_failed_asset_write_leaves_catalog_and_files_alone(self) -> None:
        self.assertEqual(self.add("a.ferrodesign", "first-one", "1.0.0")[0], 0)
        before = self.snapshot()
        png = self.src / "p.png"
        png.write_bytes(PNG_BYTES)
        real = store_add._atomic_write

        def boom(dest, data):
            if dest.endswith(".png"):
                raise OSError("no space")
            return real(dest, data)

        with mock.patch.object(store_add, "_atomic_write", side_effect=boom):
            rc, _, err = self.add("b.ferrodesign", "first-one", "1.1.0", "--preview", str(png))
        self.assertEqual(rc, 1)
        self.assertIn("no space", err)
        self.assertEqual(self.snapshot(), before)

    def test_git_commands_are_quoted_list_only_changed_paths_and_say_when_unsigned(self) -> None:
        spaced = self.root / "my store"
        self.repo.rename(spaced)
        self.repo = spaced
        png = self.src / "p.png"
        png.write_bytes(PNG_BYTES)
        rc, out, err = self.add("a.ferrodesign", "path-pack", "1.0.0", "--preview", str(png))
        self.assertEqual(rc, 0, err)
        add_line = next(l for l in out.splitlines() if " add -- " in l)
        words = shlex.split(add_line)
        self.assertEqual(words[:4], ["git", "-C", str(self.repo), "add"])
        self.assertEqual(
            sorted(words[5:]),
            ["assets/path-pack-p.png", "packages/path-pack-1.0.0.ferrodesign", "store-catalog.json"],
        )
        self.assertNotIn(" packages assets", out)
        commit = next(l for l in out.splitlines() if " commit -m " in l)
        self.assertEqual(shlex.split(commit)[:4], ["git", "-C", str(self.repo), "commit"])
        self.assertIn("WARNING: store-catalog.json.sig is missing", out)

        # Update with a signature already there: it is stale, deletions are listed.
        (self.repo / "store-catalog.json.sig").write_text("old\n")
        png2 = self.src / "q.png"
        png2.write_bytes(_png(b"2"))
        rc, out, err = self.add("b.ferrodesign", "path-pack", "1.1.0", "--preview", str(png2))
        self.assertEqual(rc, 0, err)
        self.assertIn("WARNING: store-catalog.json.sig is stale", out)
        words = shlex.split(next(l for l in out.splitlines() if " add -- " in l))
        self.assertIn("packages/path-pack-1.0.0.ferrodesign", words, "the deleted old package is listed")
        self.assertIn("assets/path-pack-p.png", words)
        self.assertNotIn("store-catalog.json.sig", words)

        rc, out, _ = self.add("c.ferrodesign", "path-pack", "1.2.0", "--preview", str(png2), sign=True)
        self.assertEqual(rc, 0)
        self.assertNotIn("WARNING", out)
        self.assertIn("store-catalog.json.sig", shlex.split(next(l for l in out.splitlines() if " add -- " in l)))

    def test_a_relative_key_path_is_made_absolute_for_the_signer(self) -> None:
        cwd = os.getcwd()
        os.chdir(self.root)
        try:
            rc, _, err = self.add("a.ferrodesign", "rel-key", "1.0.0", sign=True)
            self.assertEqual(rc, 0, err)
        finally:
            os.chdir(cwd)
        # run_cli passes an absolute path, so go through the parser with a relative one.
        os.chdir(self.root)
        try:
            pack = self.src / "z.ferrodesign"
            pack.write_bytes(_make_ferrodesign_bytes(design_id="rel-key-2"))
            out, err = io.StringIO(), io.StringIO()
            with mock.patch.object(store_add.subprocess, "run", side_effect=self._fake_sign):
                with redirect_stdout(out), redirect_stderr(err):
                    rc = store_add.main(
                        ["add", str(pack), "--repo", str(self.repo), "--key", "catalog.key", "--id", "rel-key-2",
                         "--title", "T", "--summary", "S", "--version", "1.0.0"]
                    )
        finally:
            os.chdir(cwd)
        self.assertEqual(rc, 0, err.getvalue())
        key_arg = self.sign_calls[-1]["cmd"][self.sign_calls[-1]["cmd"].index("-f") + 1]
        self.assertTrue(os.path.isabs(key_arg), key_arg)
        self.assertEqual(Path(key_arg).resolve(), self.key.resolve())


class StoreAddSymlinkTest(StoreBase):
    def test_a_symlinked_file_is_refused_and_never_deleted_through(self) -> None:
        png = self.src / "p.png"
        png.write_bytes(PNG_BYTES)
        self.assertEqual(self.add("a.ferrodesign", "owner-item", "1.0.0", "--preview", str(png))[0], 0)
        self.assertEqual(self.add("b.ferrodesign", "alias-item", "1.0.0", "--preview", str(png))[0], 0)
        shared = self.repo / "assets/owner-item-p.png"
        alias = self.repo / "assets/alias-item-p.png"
        alias.unlink()
        alias.symlink_to(shared)
        before = self.snapshot()
        self.assertTrue(shared.is_file())

        rc, _, err = self.run_cli(["remove", "alias-item"])
        self.assertEqual(rc, 1)
        self.assertIn("symlink", err.lower())
        self.assertTrue(shared.is_file(), "the file the link pointed at is untouched")
        self.assertEqual(self.snapshot(), before)

        # Cleanup itself never follows a link either.
        with self.assertRaises(store_add.ValidationError):
            store_add._resolve_inside(str(self.repo), "assets/alias-item-p.png", "cleanup path")
        deleted, failed = store_add._delete_unreferenced_files(str(self.repo), {"assets/alias-item-p.png"}, set())
        self.assertEqual((deleted, failed), ([], ["assets/alias-item-p.png"]))
        self.assertTrue(shared.is_file())

    def test_a_symlinked_directory_in_the_path_is_refused(self) -> None:
        elsewhere = self.root / "elsewhere"
        elsewhere.mkdir()
        (self.repo / "packages").symlink_to(elsewhere)
        rc, _, err = self.add("a.ferrodesign", "via-link", "1.0.0")
        self.assertEqual(rc, 1)
        self.assertIn("symlink", err.lower())
        self.assertEqual(list(elsewhere.iterdir()), [])


class StoreAddCollisionTest(StoreBase):
    def test_same_destination_across_items_needs_identical_bytes(self) -> None:
        one = self.src / "blue.png"
        one.write_bytes(_png(b"one"))
        other = self.src / "banner-blue.png"
        other.write_bytes(_png(b"two"))
        self.assertEqual(self.add("a.ferrodesign", "pack-banner", "1.0.0", "--preview", str(one))[0], 0)
        before = self.snapshot()
        # assets/pack-banner-blue.png is what both would be saved as.
        rc, _, err = self.add("b.ferrodesign", "pack", "1.0.0", "--preview", str(other))
        self.assertEqual(rc, 1)
        self.assertIn("already used by another item", err)
        self.assertEqual(self.snapshot(), before, "nothing was written")

        same = self.src / "banner-blue.png"
        same.write_bytes(_png(b"one"))
        rc, _, err = self.add("b.ferrodesign", "pack", "1.0.0", "--preview", str(same))
        self.assertEqual(rc, 0, err)
        cat = self.catalog()
        urls = {i["id"]: i["assets"][0]["url"] for i in cat["items"]}
        self.assertEqual(urls["pack"], urls["pack-banner"], "identical bytes are one shared file")
        # Removing one item keeps the file the other still uses.
        self.assertEqual(self.run_cli(["remove", "pack-banner"])[0], 0)
        self.assertTrue((self.repo / urls["pack"]).is_file())
        self.assertEqual(self.run_cli(["remove", "pack"])[0], 0)
        self.assertFalse((self.repo / urls["pack"]).exists())

    def test_same_destination_inside_one_item(self) -> None:
        a = self.src / "card-blue.png"
        a.write_bytes(_png(b"a"))
        b = self.src / "card blue.png"
        b.write_bytes(_png(b"b"))
        before = self.snapshot()
        rc, _, err = self.add("a.ferrodesign", "card-pack", "1.0.0", "--preview", str(a), str(b))
        self.assertEqual(rc, 1)
        self.assertIn("same place with different content", err)
        self.assertEqual(self.snapshot(), before)

        b.write_bytes(_png(b"a"))
        rc, _, err = self.add("a.ferrodesign", "card-pack", "1.0.0", "--preview", str(a), str(b))
        self.assertEqual(rc, 0, err)
        item = self.catalog()["items"][0]
        self.assertEqual([x["name"] for x in item["assets"]], ["card-blue.png", "card blue.png"])
        self.assertEqual(item["assets"][0]["url"], item["assets"][1]["url"])

    def test_paths_that_differ_only_by_case_collide(self) -> None:
        a = self.src / "Card.png"
        a.write_bytes(_png(b"a"))
        b = self.src / "card.png"
        b.write_bytes(_png(b"a"))
        rc, _, err = self.add("a.ferrodesign", "case-pack", "1.0.0", "--preview", str(a), str(b))
        self.assertEqual(rc, 1)
        self.assertIn("same place", err)


class StoreAddLimitsAndJsonTest(StoreBase):
    def test_files_are_read_at_most_limit_plus_one(self) -> None:
        big = self.src / "big.bin"
        big.write_bytes(b"x" * 5000)
        asked: list[int] = []
        real_open = open

        class Spy:
            def __init__(self, f):
                self._f = f

            def read(self, n=-1):
                asked.append(n)
                return self._f.read(n)

            def __enter__(self):
                return self

            def __exit__(self, *a):
                self._f.close()

        with mock.patch("builtins.open", lambda *a, **k: Spy(real_open(*a, **k))):
            with self.assertRaises(store_add.ValidationError) as ctx:
                store_add._read_bytes(str(big), 100, "the file")
        self.assertEqual(asked, [101])
        self.assertIn("100 byte limit", str(ctx.exception))
        self.assertEqual(store_add._read_bytes(str(big), 5000), b"x" * 5000)

    def test_pack_asset_and_catalog_are_read_with_their_limits(self) -> None:
        asked: list[int] = []
        real_open = open

        class Spy:
            def __init__(self, f):
                self._f = f

            def read(self, n=-1):
                asked.append(n)
                return self._f.read(n)

            def __enter__(self):
                return self

            def __exit__(self, *a):
                self._f.close()

        # An alert pack over its 512 KB limit, an asset over a tiny limit, a catalog over its limit.
        huge_alert = self.src / "huge.ferroalert"
        huge_alert.write_bytes(b"{" + b" " * (store_add.MAX_ALERT_PACKAGE_BYTES + 10) + b"}")
        with mock.patch("builtins.open", lambda *a, **k: Spy(real_open(*a, **k))):
            out, errs = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(errs):
                rc = store_add.main(
                    ["add", str(huge_alert), "--repo", str(self.repo), "--no-sign", "--id", "huge-alert",
                     "--title", "T", "--summary", "S", "--version", "1.0.0"]
                )
        self.assertEqual(rc, 1)
        self.assertIn("byte limit", errs.getvalue())
        self.assertNotIn(-1, asked, "no file is read without a size limit")
        self.assertTrue(all(n <= store_add.MAX_DESIGN_PACKAGE_BYTES + 1 for n in asked))
        self.assertIn(store_add.MAX_ALERT_PACKAGE_BYTES + 1, asked)

        (self.repo / "store-catalog.json").write_bytes(b" " * (store_add.MAX_CATALOG_BYTES + 5))
        asked.clear()
        with mock.patch("builtins.open", lambda *a, **k: Spy(real_open(*a, **k))):
            errs = io.StringIO()
            with redirect_stderr(errs):
                rc = store_add.main(["list", "--repo", str(self.repo)])
        self.assertEqual(rc, 1)
        self.assertIn("byte limit", errs.getvalue())
        self.assertEqual(asked, [store_add.MAX_CATALOG_BYTES + 1])

    def test_an_oversized_asset_is_refused_while_reading(self) -> None:
        png = self.src / "p.png"
        png.write_bytes(_png(b"y" * 300))
        with mock.patch.object(store_add, "MAX_ASSET_BYTES", 100):
            rc, _, err = self.add("a.ferrodesign", "big-asset", "1.0.0", "--preview", str(png))
        self.assertEqual(rc, 1)
        self.assertIn("100 byte limit", err)

    def test_non_finite_numbers_are_refused_before_anything_is_written(self) -> None:
        before = self.snapshot()
        for raw, label in [(b'"x": NaN', "NaN"), (b'"x": Infinity', "Infinity"), (b'"x": -Infinity', "-Infinity"), (b'"x": 1e999', "1e999")]:
            pack = _patch_zip_entry(
                _make_ferrodesign_bytes(design_id="nan-pack"),
                "designs/1.json",
                lambda d, raw=raw: d.replace(b'"description"', raw + b', "description"', 1),
            )
            rc, _, err = self.add("n.ferrodesign", "nan-pack", "1.0.0", pack=pack)
            self.assertEqual(rc, 1, label)
            self.assertIn("finite", err, label)
            self.assertEqual(self.snapshot(), before, label)

    def test_a_catalog_with_a_non_finite_number_is_refused_when_loaded(self) -> None:
        text = (self.repo / "store-catalog.json").read_text("utf-8").replace('"items": []', '"items": [], "x": NaN')
        (self.repo / "store-catalog.json").write_text(text, "utf-8")
        rc, _, err = self.run_cli(["list"])
        self.assertEqual(rc, 1)
        self.assertIn("finite", err)

    def test_the_catalog_is_never_serialised_with_nan(self) -> None:
        with self.assertRaises(store_add.ValidationError):
            store_add.catalog_bytes({"a": float("nan")})
        with self.assertRaises(store_add.ValidationError):
            store_add.catalog_bytes({"a": [float("inf")]})


class StoreAddLockTest(StoreBase):
    @unittest.skipIf(fcntl is None, "the directory lock is POSIX only")
    def test_a_second_run_waits_and_then_refuses_while_the_store_is_locked(self) -> None:
        fd = os.open(self.repo, os.O_RDONLY)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX)
            with mock.patch.object(store_add, "LOCK_WAIT_SECONDS", 0.2):
                rc, _, err = self.add("a.ferrodesign", "locked-out", "1.0.0")
            self.assertEqual(rc, 1)
            self.assertIn("another store-add run", err)
            self.assertEqual(self.catalog()["items"], [])
            with mock.patch.object(store_add, "LOCK_WAIT_SECONDS", 0.2):
                rc, _, err = self.run_cli(["remove", "whatever"])
            self.assertEqual(rc, 1)
            self.assertIn("another store-add run", err)
        finally:
            os.close(fd)
        rc, out, err = self.add("a.ferrodesign", "locked-out", "1.0.0")
        self.assertEqual(rc, 0, err)
        self.assertIn("added locked-out v1.0.0", out)

    def test_two_runs_at_once_keep_both_items(self) -> None:
        results: dict[str, int] = {}
        gate = threading.Barrier(2)
        real_validate = store_add.validate_catalog

        def slow_validate(*a, **k):
            # Each run lingers between loading and writing, where an unlocked run would lose the other's item.
            time.sleep(0.15)
            return real_validate(*a, **k)

        def run(item_id: str) -> None:
            pack = self.src / f"{item_id}.ferrodesign"
            pack.write_bytes(_make_ferrodesign_bytes(design_id=item_id))
            gate.wait()
            results[item_id] = store_add.main(
                ["add", str(pack), "--repo", str(self.repo), "--no-sign", "--id", item_id, "--title", item_id,
                 "--summary", "S", "--version", "1.0.0"]
            )

        with mock.patch.object(store_add, "validate_catalog", side_effect=slow_validate):
            with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                threads = [threading.Thread(target=run, args=(i,)) for i in ("item-one", "item-two")]
                for t in threads:
                    t.start()
                for t in threads:
                    t.join()
        self.assertEqual(results, {"item-one": 0, "item-two": 0})
        self.assertEqual(sorted(i["id"] for i in self.catalog()["items"]), ["item-one", "item-two"])


class StoreAddInputShapeTest(StoreBase):
    def test_anchors_do_not_accept_a_trailing_newline(self) -> None:
        self.assertFalse(store_add.good_store_id("good-id\n"))
        self.assertFalse(store_add.good_plugin_id("dev.you.name\n"))
        with self.assertRaises(store_add.ValidationError):
            store_add.check_sha256("sha", "a" * 64 + "\n")
        self.assertIsNone(store_add.RE_TAG.fullmatch("tag\n"))
        self.assertIsNone(store_add.RE_FIELD_KEY.fullmatch("key\n"))
        self.assertTrue(store_add.good_store_id("good-id"))

    def test_a_tag_or_id_with_a_trailing_newline_is_refused_in_a_catalog(self) -> None:
        item, _ = StoreAddValidationRefusalsTest._valid_item(self._holder())
        cat = _base_catalog()
        bad = copy.deepcopy(item)
        bad["tags"] = ["retro\n"]
        cat["items"].append(bad)
        with self.assertRaises(store_add.ValidationError) as ctx:
            store_add.validate_catalog(cat, store_dir=str(self.repo), verify_disk_files=False)
        self.assertIn("bad tag", str(ctx.exception).lower())

    def _holder(self):
        # `_valid_item` only needs `self.repo` to write the package file it describes.
        return self

    def test_build_metadata_versions_get_a_path_safe_package_name(self) -> None:
        rc, out, err = self.add("a.ferrodesign", "build-pack", "1.0.0+build.5")
        self.assertEqual(rc, 0, err)
        item = self.catalog()["items"][0]
        self.assertEqual(item["version"], "1.0.0+build.5")
        self.assertEqual(item["package"]["url"], "packages/build-pack-1.0.0_build.5.ferrodesign")
        self.assertTrue((self.repo / item["package"]["url"]).is_file())
        self.assertEqual(self.run_cli(["list"])[0], 0)
        # "+" and "-" never name the same file.
        self.assertNotEqual(
            store_add._package_rel_url("x", "1.0.0+a", "ferrodesign"),
            store_add._package_rel_url("x", "1.0.0-a", "ferrodesign"),
        )

    def test_an_item_for_jewels_alerts_is_accepted(self) -> None:
        item, _ = StoreAddValidationRefusalsTest._valid_item(self._holder())
        item = {**copy.deepcopy(item), "alert_events": ["jewels"]}
        cat = _base_catalog()
        cat["items"].append(item)
        store_add.validate_catalog(cat, store_dir=str(self.repo), verify_disk_files=False)

    def test_unhashable_or_non_text_values_give_a_plain_refusal_not_a_traceback(self) -> None:
        item, _ = StoreAddValidationRefusalsTest._valid_item(self._holder())
        for field_path, value, needle in [
            (("alert_events",), [["follow"]], "alert_events"),
            (("alert_events",), [{"a": 1}], "alert_events"),
            (("alert_events",), [7], "alert_events"),
        ]:
            cat = _base_catalog()
            bad = copy.deepcopy(item)
            bad[field_path[0]] = value
            cat["items"].append(bad)
            with self.assertRaises(store_add.ValidationError) as ctx:
                store_add.validate_catalog(cat, store_dir=str(self.repo), verify_disk_files=False)
            self.assertIn(needle, str(ctx.exception))

        plugin = copy.deepcopy(item)
        plugin.update({"kind": "plugin", "plugin_id": "dev.you.name", "plugin_kind": "panel"})
        plugin["package"] = {**plugin["package"], "format": "ferroplugin", "url": "packages/valid-alert-1.0.0.ferroalert"}
        for patch, needle in [
            ({"plugin_kind": ["panel"]}, "plugin_kind"),
            ({"plugin_kind": {"x": 1}}, "plugin_kind"),
            ({"plugin_actions": [["scene"]]}, "plugin_actions"),
            ({"plugin_actions": [{"a": 1}]}, "plugin_actions"),
        ]:
            cat = _base_catalog()
            bad = {**copy.deepcopy(plugin), **patch}
            cat["items"].append(bad)
            with self.assertRaises(store_add.ValidationError) as ctx:
                store_add.validate_catalog(cat, store_dir=str(self.repo), verify_disk_files=False)
            self.assertIn(needle, str(ctx.exception))

        cat = _base_catalog()
        bad = copy.deepcopy(item)
        bad["assets"] = [{"name": "a.png", "role": "preview", "url": "assets/a.png", "sha256": "0" * 64, "size": 3, "mime": ["image/png"]}]
        cat["items"].append(bad)
        with self.assertRaises(store_add.ValidationError) as ctx:
            store_add.validate_catalog(cat, store_dir=str(self.repo), verify_disk_files=False)
        self.assertIn("asset.mime", str(ctx.exception))

        # And through the tool: an alert bundle whose events hold a list.
        bundle = json.loads(_make_ferroalert_bytes())
        bundle["events"] = [["follow"]]
        rc, _, err = self.add("bad.ferroalert", "bad-events", "1.0.0", pack=json.dumps(bundle).encode())
        self.assertEqual(rc, 1)
        self.assertIn("unsupported event key", err)
        self.assertNotIn("Traceback", err)


def _make_alert_design_bytes(
    *,
    design_id: str = "sparky-test",
    schema: int = 4,
    media_kind: str = "graphic",
    graphic: str | None = "sparky-peeks",
    built_in: bool = False,
    branded: bool = False,
) -> bytes:
    media_slot: dict = {"kind": media_kind, "ref": None}
    if graphic is not None:
        media_slot["graphic"] = graphic
    design = {
        "schema": schema,
        "id": design_id,
        "name": "Sparky Test",
        "description": "Character alert design",
        "tags": {"style": "playful", "motion": "bouncy"},
        "pro": False,
        "built_in": built_in,
        "branded": branded,
        "origin": {"type": "built_in", "from": None},
        "kind": "alert",
        "content": {
            "events": {
                "follow": {
                    "variations": [
                        {
                            "id": "follow-0",
                            "name": "Every follow",
                            "condition": None,
                            "priority": 0,
                            "look": {
                                "frame": "none",
                                "layout": "above",
                                "media": media_slot,
                                "media_size": 240,
                                "title": "{name} followed!",
                                "body": "",
                                "css": "",
                            },
                        }
                    ]
                }
            }
        },
    }
    manifest = {
        "format": "ferrodesign",
        "version": 1,
        "app_version": "4.2.0",
        "created_at": 0,
        "name": "Sparky Test",
        "kind": "alert",
        "designs": 1,
        "files": {},
    }
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("manifest.json", json.dumps(manifest))
        zf.writestr("designs/1.json", json.dumps(design))
    return buf.getvalue()


def _cargo_tauri_available() -> bool:
    env = os.environ.copy()
    cargo_bin = os.path.expanduser("~/.cargo/bin")
    env["PATH"] = f"{cargo_bin}{os.pathsep}{env.get('PATH', '')}"
    try:
        proc = subprocess.run(["cargo", "tauri", "signer", "--help"], env=env, capture_output=True)
        return proc.returncode == 0
    except OSError:
        return False


class StoreSchemaCompactAndVerifyTest(StoreBase):
    def test_accepts_every_known_design_schema_and_graphic_media_and_refuses_newer_or_bad_graphic(self) -> None:
        for schema in range(1, store_add.MAX_DESIGN_SCHEMA + 1):
            pack = _make_alert_design_bytes(
                design_id=f"schema-{schema}",
                schema=schema,
                media_kind="graphic",
                graphic="sparky-peeks",
            )
            rc, _, err = self.add(f"s{schema}.ferrodesign", f"schema-{schema}", "1.0.0", pack=pack)
            self.assertEqual(rc, 0, f"schema {schema} failed: {err}")
            item = next(i for i in self.catalog()["items"] if i["id"] == f"schema-{schema}")
            self.assertEqual(item["schema_version"], schema)

        for bad_schema in (0, store_add.MAX_DESIGN_SCHEMA + 1, True):
            pack = _patch_zip_entry(
                _make_ferrodesign_bytes(design_id="bad-schema"),
                "designs/1.json",
                lambda d, s=bad_schema: json.dumps({**json.loads(d), "schema": s}).encode("utf-8"),
            )
            rc, _, err = self.add("bad-schema.ferrodesign", "bad-schema", "1.0.0", pack=pack)
            self.assertEqual(rc, 1)
            self.assertIn("schema", err.lower())

        # Invalid graphic character or graphic on non-graphic media are refused.
        bad_gfx = _make_alert_design_bytes(design_id="bad-gfx", schema=4, media_kind="graphic", graphic="not-a-char")
        rc, _, err = self.add("bad-gfx.ferrodesign", "bad-gfx", "1.0.0", pack=bad_gfx)
        self.assertEqual(rc, 1)
        self.assertIn("graphic", err.lower())

        missing_gfx = _make_alert_design_bytes(design_id="no-gfx", schema=4, media_kind="graphic", graphic=None)
        rc, _, err = self.add("no-gfx.ferrodesign", "no-gfx", "1.0.0", pack=missing_gfx)
        self.assertEqual(rc, 1)
        self.assertIn("graphic", err.lower())

        wrong_kind = _make_alert_design_bytes(design_id="wrong-k", schema=4, media_kind="emblem", graphic="sparky-peeks")
        rc, _, err = self.add("wrong-k.ferrodesign", "wrong-k", "1.0.0", pack=wrong_kind)
        self.assertEqual(rc, 1)
        self.assertIn("graphic", err.lower())

        # Brand layer (`config.type: "brand"`) is forbidden on non-core store designs.
        brand_layer_pack = _patch_zip_entry(
            _make_ferrodesign_bytes(design_id="brand-pack"),
            "designs/1.json",
            lambda raw: json.dumps(
                {
                    **json.loads(raw),
                    "content": {
                        "scenes": [
                            {
                                "key": "in_game",
                                "name": "In game",
                                "width": 1920,
                                "height": 1080,
                                "background": "#0a0b0d",
                                "layers": [
                                    {
                                        "id": "mark",
                                        "kind": "layer",
                                        "x": 10,
                                        "y": 10,
                                        "w": 24,
                                        "h": 24,
                                        "config": {"type": "brand", "variant": "mark"},
                                    }
                                ],
                            }
                        ]
                    },
                }
            ).encode("utf-8"),
        )
        rc, _, err = self.add("brand.ferrodesign", "brand-pack", "1.0.0", pack=brand_layer_pack)
        self.assertEqual(rc, 1)
        self.assertIn("brand", err.lower())

    def test_writes_compact_json_and_warns_at_1_5_mb_and_refuses_over_2_mb(self) -> None:
        rc, _, err = self.add("a.ferrodesign", "compact-pack", "1.0.0")
        self.assertEqual(rc, 0, err)
        raw = (self.repo / "store-catalog.json").read_text("utf-8")
        self.assertTrue(raw.endswith("\n"))
        self.assertEqual(raw.count("\n"), 1, "catalog must be single-line compact JSON")
        self.assertNotIn(": ", raw.split('"description"')[0])

        with mock.patch.object(store_add, "WARN_CATALOG_BYTES", 200), \
             mock.patch.object(store_add, "MAX_CATALOG_BYTES", 500_000):
            rc_warn, _, err_warn = self.add("b.ferrodesign", "warn-pack", "1.0.0")
            self.assertEqual(rc_warn, 0, err_warn)
            self.assertIn("warning", err_warn.lower())
            self.assertIn("limit", err_warn.lower())

        before_bytes = (self.repo / "store-catalog.json").read_bytes()
        limit = len(before_bytes) + 50
        with mock.patch.object(store_add, "WARN_CATALOG_BYTES", limit), \
             mock.patch.object(store_add, "MAX_CATALOG_BYTES", limit):
            rc_big, _, err_big = self.add("c.ferrodesign", "too-big-pack", "1.0.0")
            self.assertEqual(rc_big, 1)
            self.assertIn(f"max is {limit} bytes", err_big.lower())
            self.assertEqual((self.repo / "store-catalog.json").read_bytes(), before_bytes)

    def test_validates_core_abilities_pulled_and_revoked_key_hashes(self) -> None:
        item, _ = StoreAddValidationRefusalsTest._valid_item(self)
        cat = _base_catalog()
        cat["pulled"] = [{"id": "old-bad-pack", "reason": "Display crash", "pulled_at": 1_796_218_426_784}]
        cat["revoked_key_hashes"] = ["a" * 64]
        valid = {**copy.deepcopy(item), "schema_version": 5, "abilities": ["design.v5", "alert.sandbox.v1"]}
        cat["items"].append(valid)
        store_add.validate_catalog(cat, store_dir=str(self.repo), verify_disk_files=False)

        # Cannot have pulled item still in items, or pull builtin.sparky-peeks.
        both = copy.deepcopy(cat)
        both["pulled"].append({"id": valid["id"], "reason": "Overlap", "pulled_at": 1_796_218_426_785})
        with self.assertRaises(store_add.ValidationError) as ctx:
            store_add.validate_catalog(both, store_dir=str(self.repo), verify_disk_files=False)
        self.assertIn("pulled", str(ctx.exception).lower())

        sparky = copy.deepcopy(cat)
        sparky["pulled"].append({"id": store_add.DEFAULT_ALERT_ID, "reason": "No", "pulled_at": 1_796_218_426_785})
        with self.assertRaises(store_add.ValidationError) as ctx:
            store_add.validate_catalog(sparky, store_dir=str(self.repo), verify_disk_files=False)
        self.assertIn("sparky-peeks", str(ctx.exception).lower())

        # Core item validation: requires builtin.* id, ferrocast creator, preview.design with built_in=True.
        core_item = {
            **copy.deepcopy(item),
            "id": "builtin.test-core",
            "package": {**item["package"], "format": "ferrodesign"},
            "core": True,
            "preview": {
                **item["preview"],
                "design": {
                    "schema": 4,
                    "id": "builtin.test-core",
                    "name": "Core Test",
                    "description": "Core",
                    "tags": {"style": "tech", "motion": "smooth"},
                    "built_in": True,
                    "branded": True,
                    "origin": {"type": "built_in", "from": None},
                    "kind": "alert",
                    "content": {"events": {"follow": {"variations": [{"id": "f0", "name": "Every follow", "condition": None, "priority": 0, "look": {"media": {"kind": "graphic", "ref": None, "graphic": "sparky-peeks"}, "css": ""}}]}}},
                },
            },
        }
        core_cat = _base_catalog()
        core_cat["items"].append(core_item)
        store_add.validate_catalog(core_cat, store_dir=str(self.repo), verify_disk_files=False)

        bad_core_no_design = copy.deepcopy(core_cat)
        bad_core_no_design["items"][0]["preview"].pop("design")
        with self.assertRaises(store_add.ValidationError):
            store_add.validate_catalog(bad_core_no_design, store_dir=str(self.repo), verify_disk_files=False)

        bad_core_id = copy.deepcopy(core_cat)
        bad_core_id["items"][0]["id"] = "community.not-builtin"
        with self.assertRaises(store_add.ValidationError):
            store_add.validate_catalog(bad_core_id, store_dir=str(self.repo), verify_disk_files=False)

        # Invalid schema_version (above MAX_DESIGN_SCHEMA) or invalid ability slug refused.
        bad_sv = copy.deepcopy(cat)
        bad_sv["items"][0]["schema_version"] = store_add.MAX_DESIGN_SCHEMA + 1
        with self.assertRaises(store_add.ValidationError):
            store_add.validate_catalog(bad_sv, store_dir=str(self.repo), verify_disk_files=False)

        bad_ab = copy.deepcopy(cat)
        bad_ab["items"][0]["abilities"] = ["Bad Ability!"]
        with self.assertRaises(store_add.ValidationError):
            store_add.validate_catalog(bad_ab, store_dir=str(self.repo), verify_disk_files=False)

        # `pulled` entries follow docs/API.md (`reason?`, `pulled_at?` optional; empty reason allowed).
        minimal_pulled = copy.deepcopy(cat)
        minimal_pulled["pulled"] = [{"id": "old-bad-pack"}]
        store_add.validate_catalog(minimal_pulled, store_dir=str(self.repo), verify_disk_files=False)

        empty_reason_pulled = copy.deepcopy(cat)
        empty_reason_pulled["pulled"] = [{"id": "old-bad-pack", "reason": ""}]
        store_add.validate_catalog(empty_reason_pulled, store_dir=str(self.repo), verify_disk_files=False)

        bad_pulled_ts = copy.deepcopy(cat)
        bad_pulled_ts["pulled"] = [{"id": "old-bad-pack", "pulled_at": -1}]
        with self.assertRaises(store_add.ValidationError):
            store_add.validate_catalog(bad_pulled_ts, store_dir=str(self.repo), verify_disk_files=False)

        for bad_entry in (
            {"id": "old-bad-pack", "reason": None},
            {"id": "old-bad-pack", "pulled_at": None},
        ):
            bad_null_pulled = copy.deepcopy(cat)
            bad_null_pulled["pulled"] = [bad_entry]
            with self.assertRaises(store_add.ValidationError):
                store_add.validate_catalog(bad_null_pulled, store_dir=str(self.repo), verify_disk_files=False)

        # `list` handles minimal pulled entries (omitted `reason`/`pulled_at`).
        (self.repo / "store-catalog.json").write_bytes(store_add.catalog_bytes(minimal_pulled))
        rc_ls, out_ls, err_ls = self.run_cli(["list"])
        self.assertEqual(rc_ls, 0, err_ls)
        self.assertIn("old-bad-pack", out_ls)

        # `revoked_key_hashes` allows up to 64 hashes (matching docs/API.md and Rust .take(64)).
        rev64 = copy.deepcopy(cat)
        rev64["revoked_key_hashes"] = [f"{i:064x}" for i in range(64)]
        store_add.validate_catalog(rev64, store_dir=str(self.repo), verify_disk_files=False)

        rev65 = copy.deepcopy(cat)
        rev65["revoked_key_hashes"] = [f"{i:064x}" for i in range(65)]
        with self.assertRaises(store_add.ValidationError):
            store_add.validate_catalog(rev65, store_dir=str(self.repo), verify_disk_files=False)

    def test_add_updates_inferred_scenes_hint_and_has_alerts_on_theme_update(self) -> None:
        pack1 = _make_ferrodesign_bytes(design_id="theme-hints")
        rc1, _, err1 = self.add("h1.ferrodesign", "theme-hints", "1.0.0", pack=pack1)
        self.assertEqual(rc1, 0, err1)
        item1 = self.catalog()["items"][0]
        self.assertEqual(item1["preview"]["scenes_hint"], 1)
        self.assertFalse(item1["preview"]["has_alerts"])

        pack2 = _patch_zip_entry(
            pack1,
            "designs/1.json",
            lambda raw: json.dumps(
                {
                    **json.loads(raw),
                    "content": {
                        "alert_design": "builtin.sparky-peeks",
                        "scenes": [
                            json.loads(raw)["content"]["scenes"][0],
                            {**json.loads(raw)["content"]["scenes"][0], "key": "brb", "name": "BRB"},
                        ],
                    },
                }
            ).encode("utf-8"),
        )
        rc2, _, err2 = self.add("h2.ferrodesign", "theme-hints", "1.1.0", pack=pack2)
        self.assertEqual(rc2, 0, err2)
        item2 = self.catalog()["items"][0]
        self.assertEqual(item2["preview"]["scenes_hint"], 2)
        self.assertTrue(item2["preview"]["has_alerts"])

        # Explicit flags override inferred hints.
        rc3, _, err3 = self.add(
            "h3.ferrodesign", "theme-hints", "1.2.0", "--scenes-hint", "7", "--no-has-alerts", pack=pack2
        )
        self.assertEqual(rc3, 0, err3)
        item3 = self.catalog()["items"][0]
        self.assertEqual(item3["preview"]["scenes_hint"], 7)
        self.assertFalse(item3["preview"]["has_alerts"])

    @unittest.skipUnless(STORE_CATALOG_RS.is_file(), "Ferrocast Rust repo not present")
    def test_verify_opens_committed_rust_fixture_and_rejects_tampering(self) -> None:
        fixture_dir = REPO_ROOT / "crates" / "engine" / "testdata" / "store_catalog"
        pub_key = (fixture_dir / "test-key.pub").read_text("utf-8").strip()
        # Copy fixture files into self.repo so verify checks disk sha256 + sig cleanly.
        shutil_dir = self.root / "fixture_repo"
        shutil_dir.mkdir()
        (shutil_dir / "packages").mkdir()
        (shutil_dir / "assets").mkdir()
        (shutil_dir / "store-catalog.json").write_bytes((fixture_dir / "catalog.json").read_bytes())
        (shutil_dir / "store-catalog.json.sig").write_bytes((fixture_dir / "catalog.json.sig").read_bytes())
        for sub in ("packages", "assets"):
            for p in (fixture_dir / sub).iterdir():
                if p.is_file():
                    (shutil_dir / sub / p.name).write_bytes(p.read_bytes())

        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            rc = store_add.main(["verify", "--repo", str(shutil_dir), "--pubkey", pub_key])
        self.assertEqual(rc, 0, err.getvalue())
        self.assertIn("verified", out.getvalue().lower())

        # Wrong pubkey fails.
        wrong_pub = (REPO_ROOT / "crates" / "engine" / "testdata" / "catalog" / "test-key.pub").read_text("utf-8").strip()
        out2, err2 = io.StringIO(), io.StringIO()
        with redirect_stdout(out2), redirect_stderr(err2):
            rc2 = store_add.main(["verify", "--repo", str(shutil_dir), "--pubkey", wrong_pub])
        self.assertEqual(rc2, 1)
        self.assertIn("signature", err2.getvalue().lower())

        # Tampered catalog fails signature.
        raw = (shutil_dir / "store-catalog.json").read_bytes()
        (shutil_dir / "store-catalog.json").write_bytes(raw.replace(b"Aurora Pulse", b"Aurora Tampr"))
        out3, err3 = io.StringIO(), io.StringIO()
        with redirect_stdout(out3), redirect_stderr(err3):
            rc3 = store_add.main(["verify", "--repo", str(shutil_dir), "--pubkey", pub_key])
        self.assertEqual(rc3, 1)
        self.assertIn("signature", err3.getvalue().lower())

    @unittest.skipUnless(_cargo_tauri_available(), "cargo tauri signer not installed")
    def test_real_generated_temp_key_signs_and_verifies_without_reading_secret_key(self) -> None:
        key_dir = self.root / "keys"
        key_dir.mkdir()
        key_path = key_dir / "test-catalog.key"
        env = os.environ.copy()
        cargo_bin = os.path.expanduser("~/.cargo/bin")
        env["PATH"] = f"{cargo_bin}{os.pathsep}{env.get('PATH', '')}"
        env["CI"] = "true"
        env["TAURI_SIGNING_PRIVATE_KEY_PASSWORD"] = "ephemeral-test-pw"
        gen = subprocess.run(
            ["cargo", "tauri", "signer", "generate", "-p", "ephemeral-test-pw", "-w", str(key_path)],
            env=env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(gen.returncode, 0, gen.stderr)
        pub_path = key_dir / "test-catalog.key.pub"
        self.assertTrue(pub_path.is_file())

        pack = self.src / "real-sign.ferrodesign"
        pack.write_bytes(_make_alert_design_bytes(design_id="real-sign", schema=4))
        out, err = io.StringIO(), io.StringIO()
        with mock.patch.dict(os.environ, {"TAURI_SIGNING_PRIVATE_KEY_PASSWORD": "ephemeral-test-pw"}):
            with redirect_stdout(out), redirect_stderr(err):
                rc = store_add.main(
                    [
                        "add",
                        str(pack),
                        "--repo",
                        str(self.repo),
                        "--key",
                        str(key_path),
                        "--id",
                        "real-sign",
                        "--title",
                        "Real Sign",
                        "--summary",
                        "Signed with generated temp key",
                        "--version",
                        "1.0.0",
                    ]
                )
        self.assertEqual(rc, 0, err.getvalue())

        v_out, v_err = io.StringIO(), io.StringIO()
        with redirect_stdout(v_out), redirect_stderr(v_err):
            v_rc = store_add.main(["verify", "--repo", str(self.repo), "--pubkey", str(pub_path)])
        self.assertEqual(v_rc, 0, v_err.getvalue())
        self.assertIn("verified", v_out.getvalue().lower())

        # Revoking the signing key hash makes verify reject signatures from that key.
        pub_b64 = pub_path.read_text("utf-8").strip()
        revoked_hash = hashlib.sha256(pub_b64.encode("utf-8")).hexdigest()
        cat = self.catalog()
        cat["revoked_key_hashes"] = [revoked_hash]
        (self.repo / "store-catalog.json").write_bytes(store_add.catalog_bytes(cat))
        with mock.patch.dict(os.environ, {"TAURI_SIGNING_PRIVATE_KEY_PASSWORD": "ephemeral-test-pw"}):
            out_s, err_s = io.StringIO(), io.StringIO()
            with redirect_stdout(out_s), redirect_stderr(err_s):
                rc_s = store_add.main(["sign", "--repo", str(self.repo), "--key", str(key_path)])
            self.assertEqual(rc_s, 0, err_s.getvalue())

        rv_out, rv_err = io.StringIO(), io.StringIO()
        with redirect_stdout(rv_out), redirect_stderr(rv_err):
            rv_rc = store_add.main(["verify", "--repo", str(self.repo), "--pubkey", str(pub_path)])
        self.assertEqual(rv_rc, 1)
        self.assertIn("revoked", rv_err.getvalue().lower())


def _write_export_folder(
    export_dir: Path,
    specs: list[tuple[str, str, str, bytes]],
    *,
    creator_id: str = "ferrocast",
    include_preview_design: bool = True,
    preview_built_in: bool = False,
) -> dict:
    (export_dir / "packages").mkdir(parents=True, exist_ok=True)
    (export_dir / "assets").mkdir(parents=True, exist_ok=True)
    items = []
    for item_id, kind, title, pkg_bytes in specs:
        pkg_rel = f"packages/{item_id}-1.0.0.ferrodesign"
        (export_dir / pkg_rel).write_bytes(pkg_bytes)
        with zipfile.ZipFile(io.BytesIO(pkg_bytes), "r") as zf:
            design = json.loads(zf.read("designs/1.json"))
        design["built_in"] = preview_built_in
        preview: dict = {
            "palette": ["#101216", "#33d4ff", "#ffa424"],
            "style": design["tags"]["style"],
            "motion": design["tags"]["motion"],
            "headline": title,
            "subline": f"{title} summary",
        }
        if include_preview_design:
            preview["design"] = design
        item: dict = {
            "id": item_id,
            "kind": kind,
            "title": title,
            "summary": f"{title} summary.",
            "version": "1.0.0",
            "creator_id": creator_id,
            "tags": ["core", design["tags"]["style"], design["tags"]["motion"]],
            "license": "GPL-3.0-only",
            "sandboxed": False,
            "featured": False,
            "min_app_version": "4.1.2" if design["schema"] == 4 else "1.0.0",
            "created_at": 0,
            "updated_at": 0,
            "package": {
                "format": "ferrodesign",
                "url": pkg_rel,
                "sha256": _sha256(pkg_bytes),
                "size": len(pkg_bytes),
            },
            "assets": [],
            "stats": {"installs": 0, "rating_avg": 0.0, "rating_count": 0},
            "preview": preview,
        }
        if kind == "alert":
            item["alert_events"] = ["follow"]
        items.append(item)
    cat = {
        "version": 1,
        "generated_at": 1_796_700_000_000,
        "creators": [_base_catalog()["creators"][0]],
        "items": items,
    }
    (export_dir / "store-catalog.json").write_text(json.dumps(cat), encoding="utf-8")
    return cat


class StoreSlice6SubcommandsTest(StoreBase):
    def test_sync_builtins_imports_updates_prunes_and_preserves_community_items(self) -> None:
        # Start with one community pack in the store.
        rc_c, _, err_c = self.add("comm.ferrodesign", "community-pack", "1.0.0")
        self.assertEqual(rc_c, 0, err_c)

        exp1 = self.root / "export1"
        _write_export_folder(
            exp1,
            [
                ("builtin.sparky-peeks", "alert", "Sparky peeks", _make_alert_design_bytes(design_id="builtin.sparky-peeks", schema=4)),
                ("builtin.forge", "theme", "Forge", _make_ferrodesign_bytes(design_id="builtin.forge", kind="theme")),
                ("builtin.old-scene", "overlay", "Old Scene", _make_ferrodesign_bytes(design_id="builtin.old-scene", kind="scene", manifest_kind="scene")),
            ],
            preview_built_in=False,
        )
        rc, out, err = self.run_cli(["sync-builtins", str(exp1)], sign=True)
        self.assertEqual(rc, 0, err)
        self.assertIn("synced 3 core", out.lower())
        cat = self.catalog()
        by_id = {i["id"]: i for i in cat["items"]}
        self.assertIn("community-pack", by_id)
        self.assertFalse(by_id["community-pack"].get("core", False))
        for cid in ("builtin.sparky-peeks", "builtin.forge", "builtin.old-scene"):
            self.assertTrue(by_id[cid]["core"])
            self.assertTrue(by_id[cid]["preview"]["design"]["built_in"])
            self.assertTrue((self.repo / by_id[cid]["package"]["url"]).is_file())
            with zipfile.ZipFile(self.repo / by_id[cid]["package"]["url"]) as zf:
                pkg_d = json.loads(zf.read("designs/1.json"))
                self.assertFalse(pkg_d["built_in"])
                self.assertFalse(pkg_d["branded"])
        self.assertEqual(by_id["builtin.sparky-peeks"]["schema_version"], 4)

        # Curate builtin.forge as featured; a subsequent sync should preserve featured and prune old-scene.
        rc_f, _, err_f = self.run_cli(["curate", "--feature", "builtin.forge"])
        self.assertEqual(rc_f, 0, err_f)

        exp2 = self.root / "export2"
        _write_export_folder(
            exp2,
            [
                ("builtin.sparky-peeks", "alert", "Sparky peeks", _make_alert_design_bytes(design_id="builtin.sparky-peeks", schema=4)),
                ("builtin.forge", "theme", "Forge Updated", _make_ferrodesign_bytes(design_id="builtin.forge", kind="theme")),
            ],
            preview_built_in=True,
        )
        rc2, _, err2 = self.run_cli(["sync-builtins", str(exp2)])
        self.assertEqual(rc2, 0, err2)
        cat2 = self.catalog()
        by_id2 = {i["id"]: i for i in cat2["items"]}
        self.assertIn("community-pack", by_id2)
        self.assertNotIn("builtin.old-scene", by_id2)
        self.assertFalse((self.repo / "packages/builtin.old-scene-1.0.0.ferrodesign").exists())
        self.assertTrue(by_id2["builtin.forge"]["featured"])
        self.assertEqual(by_id2["builtin.forge"]["title"], "Forge Updated")

        # --no-prune keeps removed core item if requested.
        exp3 = self.root / "export3"
        _write_export_folder(
            exp3,
            [("builtin.sparky-peeks", "alert", "Sparky peeks", _make_alert_design_bytes(design_id="builtin.sparky-peeks", schema=4))],
        )
        rc3, _, err3 = self.run_cli(["sync-builtins", str(exp3), "--no-prune"])
        self.assertEqual(rc3, 0, err3)
        self.assertIn("builtin.forge", {i["id"] for i in self.catalog()["items"]})

    def test_sync_builtins_refuses_bad_ids_non_ferrocast_and_pulled_items(self) -> None:
        exp_bad = self.root / "export_bad"
        _write_export_folder(
            exp_bad,
            [("not-builtin", "theme", "Not Builtin", _make_ferrodesign_bytes(design_id="not-builtin"))],
        )
        rc, _, err = self.run_cli(["sync-builtins", str(exp_bad)])
        self.assertEqual(rc, 1)
        self.assertIn("builtin.", err)

        exp_ok = self.root / "export_ok"
        _write_export_folder(
            exp_ok,
            [("builtin.spark-burst", "alert", "Spark burst", _make_alert_design_bytes(design_id="builtin.spark-burst", schema=4, graphic="spark-burst"))],
        )
        self.assertEqual(self.run_cli(["sync-builtins", str(exp_ok)])[0], 0)
        self.assertEqual(self.run_cli(["pull", "builtin.spark-burst", "--reason", "Crash fix"])[0], 0)

        # Re-syncing a pulled item fails unless --skip-pulled is passed.
        rc_p, _, err_p = self.run_cli(["sync-builtins", str(exp_ok)])
        self.assertEqual(rc_p, 1)
        self.assertIn("pulled", err_p.lower())

        # With another non-pulled item, --skip-pulled imports the rest cleanly.
        exp_mix = self.root / "export_mix"
        _write_export_folder(
            exp_mix,
            [
                ("builtin.spark-burst", "alert", "Spark burst", _make_alert_design_bytes(design_id="builtin.spark-burst", schema=4, graphic="spark-burst")),
                ("builtin.sparky-peeks", "alert", "Sparky peeks", _make_alert_design_bytes(design_id="builtin.sparky-peeks", schema=4)),
            ],
        )
        rc_sp, out_sp, err_sp = self.run_cli(["sync-builtins", str(exp_mix), "--skip-pulled"])
        self.assertEqual(rc_sp, 0, err_sp)
        ids = {i["id"] for i in self.catalog()["items"]}
        self.assertEqual(ids, {"builtin.sparky-peeks"})
        self.assertIn("skipped", out_sp.lower())

    def test_sync_builtins_with_real_web_exporter_and_129_items_fits_under_2_mb(self) -> None:
        web_cli = REPO_ROOT.parent / "ferrocast-web-rel42" / "tools" / "export-builtins.mjs"
        if not web_cli.is_file() or shutil.which("node") is None:
            self.skipTest("sibling ferrocast-web-rel42 exporter or node not present")

        exp_dir = self.root / "real_web_export"
        proc = subprocess.run(
            ["node", str(web_cli), "--out", str(exp_dir), "--generated-at", "1796700000000"],
            capture_output=True,
            text=True,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        rc, _, err = self.run_cli(["sync-builtins", str(exp_dir)])
        self.assertEqual(rc, 0, err)
        cat = self.catalog()
        core_items = [i for i in cat["items"] if i.get("core")]
        self.assertEqual(len(core_items), 100)
        self.assertTrue(all(i["preview"]["design"]["built_in"] for i in core_items))

        # Add 29 lightweight community items (matching 100 core + 29 community) -> must fit < 2 MiB.
        for n in range(29):
            pack = _make_ferrodesign_bytes(design_id=f"comm-item-{n:02d}")
            pkg_rel = f"packages/comm-item-{n:02d}-1.0.0.ferrodesign"
            (self.repo / pkg_rel).write_bytes(pack)
            cat["items"].append(
                {
                    "id": f"comm-item-{n:02d}",
                    "kind": "theme",
                    "title": f"Community Theme {n}",
                    "summary": "Community theme with WebP previews and no redundant preview.design.",
                    "version": "1.0.0",
                    "creator_id": "ferrocast",
                    "tags": ["minimal", "smooth", "theme"],
                    "license": "CC-BY-4.0",
                    "sandboxed": False,
                    "featured": False,
                    "created_at": 1_796_700_000_000,
                    "updated_at": 1_796_700_000_000,
                    "package": {
                        "format": "ferrodesign",
                        "url": pkg_rel,
                        "sha256": _sha256(pack),
                        "size": len(pack),
                    },
                    "assets": [],
                    "stats": {"installs": 0, "rating_avg": 0.0, "rating_count": 0},
                    "preview": {
                        "palette": ["#101216", "#33d4ff", "#ffa424"],
                        "style": "minimal",
                        "motion": "smooth",
                        "scenes_hint": 6,
                        "has_alerts": True,
                    },
                }
            )
        cat["generated_at"] += 1
        raw = store_add.catalog_bytes(cat)
        self.assertLess(len(raw), store_add.MAX_CATALOG_BYTES)
        store_add.validate_catalog(cat, store_dir=str(self.repo), verify_disk_files=False)

    def test_edit_updates_metadata_previews_and_drops_community_preview_design(self) -> None:
        png1 = self.src / "old.png"
        png1.write_bytes(_png(b"old"))
        png2 = self.src / "new.png"
        png2.write_bytes(_png(b"new"))
        self.assertEqual(self.add("edit.ferrodesign", "edit-me", "1.0.0", "--preview", str(png1))[0], 0)

        # Empty edit is refused.
        rc_empty, _, err_empty = self.run_cli(["edit", "edit-me"])
        self.assertEqual(rc_empty, 1)
        self.assertIn("at least one", err_empty.lower())

        rc, out, err = self.run_cli(
            [
                "edit",
                "edit-me",
                "--title",
                "Edited Title",
                "--summary",
                "Updated summary text.",
                "--tags",
                "bold,cozy",
                "--featured",
                "--min-app-version",
                "4.2.0",
                "--schema-version",
                "5",
                "--abilities",
                "design.v5,alert.sandbox.v1",
                "--palette",
                "#000000",
                "#111111",
                "#222222",
                "--style",
                "bold",
                "--motion",
                "bouncy",
                "--headline",
                "New Headline",
                "--subline",
                "New Subline",
                "--scenes-hint",
                "6",
                "--has-alerts",
                "--preview",
                str(png2),
                "--drop-preview-design",
            ],
            sign=True,
        )
        self.assertEqual(rc, 0, err)
        self.assertIn("edited edit-me", out.lower())
        item = self.catalog()["items"][0]
        self.assertEqual(item["title"], "Edited Title")
        self.assertEqual(item["summary"], "Updated summary text.")
        self.assertEqual(item["tags"], ["bold", "cozy"])
        self.assertTrue(item["featured"])
        self.assertEqual(item["min_app_version"], "4.2.0")
        self.assertEqual(item["schema_version"], 5)
        self.assertEqual(item["abilities"], ["design.v5", "alert.sandbox.v1"])
        self.assertEqual(item["preview"]["palette"], ["#000000", "#111111", "#222222"])
        self.assertEqual(item["preview"]["scenes_hint"], 6)
        self.assertTrue(item["preview"]["has_alerts"])
        self.assertNotIn("design", item["preview"])
        self.assertFalse((self.repo / "assets/edit-me-old.png").exists())
        self.assertTrue((self.repo / "assets/edit-me-new.png").is_file())

        # Clear optional fields & drop-preview-design refused on core item.
        rc_clr, _, err_clr = self.run_cli(
            ["edit", "edit-me", "--clear-min-app-version", "--clear-abilities", "--clear-tags"]
        )
        self.assertEqual(rc_clr, 0, err_clr)
        cleared = self.catalog()["items"][0]
        self.assertNotIn("min_app_version", cleared)
        self.assertNotIn("abilities", cleared)
        self.assertEqual(cleared["tags"], [])

        exp = self.root / "exp_core_edit"
        _write_export_folder(exp, [("builtin.forge", "theme", "Forge", _make_ferrodesign_bytes(design_id="builtin.forge"))])
        self.assertEqual(self.run_cli(["sync-builtins", str(exp)])[0], 0)
        rc_core, _, err_core = self.run_cli(["edit", "builtin.forge", "--drop-preview-design"])
        self.assertEqual(rc_core, 1)
        self.assertIn("core", err_core.lower())

    def test_pull_tombstones_item_deletes_files_blocks_sparky_peeks_and_blocks_readd(self) -> None:
        png = self.src / "p.png"
        png.write_bytes(PNG_BYTES)
        self.assertEqual(self.add("p.ferrodesign", "bad-pack", "1.0.0", "--preview", str(png))[0], 0)
        rc, out, err = self.run_cli(["pull", "bad-pack", "--reason", "Broken shader asset"], sign=True)
        self.assertEqual(rc, 0, err)
        self.assertIn("pulled bad-pack", out.lower())
        cat = self.catalog()
        self.assertEqual(cat["items"], [])
        self.assertEqual(len(cat["pulled"]), 1)
        self.assertEqual(cat["pulled"][0]["id"], "bad-pack")
        self.assertEqual(cat["pulled"][0]["reason"], "Broken shader asset")
        self.assertFalse((self.repo / "packages/bad-pack-1.0.0.ferrodesign").exists())
        self.assertFalse((self.repo / "assets/bad-pack-p.png").exists())

        # Pulling an already-removed id still records tombstone; duplicate pull is refused.
        rc_rm_pull, _, err_rm_pull = self.run_cli(["pull", "previously-deleted", "--reason", "Legal request"])
        self.assertEqual(rc_rm_pull, 0, err_rm_pull)
        rc_dup, _, err_dup = self.run_cli(["pull", "bad-pack", "--reason", "Again"])
        self.assertEqual(rc_dup, 1)
        self.assertIn("already in pulled", err_dup.lower())

        # Refuses pulling builtin.sparky-peeks.
        rc_sp, _, err_sp = self.run_cli(["pull", "builtin.sparky-peeks", "--reason", "Try pulling default"])
        self.assertEqual(rc_sp, 1)
        self.assertIn("sparky-peeks", err_sp.lower())

        # Refuses re-adding a pulled item id.
        rc_readd, _, err_readd = self.add("p2.ferrodesign", "bad-pack", "1.0.1")
        self.assertEqual(rc_readd, 1)
        self.assertIn("pulled", err_readd.lower())

    def test_undo_restores_previous_git_catalog_and_files_with_strictly_higher_generated_at(self) -> None:
        def git(*args: str) -> str:
            p = subprocess.run(["git", "-C", str(self.repo), *args], capture_output=True, text=True, check=True)
            return p.stdout.strip()

        git("init")
        git("config", "user.name", "Test")
        git("config", "user.email", "test@example.com")

        png1 = self.src / "v1.png"
        png1.write_bytes(_png(b"v1"))
        self.assertEqual(self.add("v1.ferrodesign", "pack-a", "1.0.0", "--preview", str(png1))[0], 0)
        git("add", ".")
        git("commit", "-m", "v1: pack-a 1.0.0")
        v1_cat = self.catalog()

        # Commit 2: update pack-a to 1.1.0 (deletes 1.0.0 pkg and v1.png) and add pack-b.
        png2 = self.src / "v2.png"
        png2.write_bytes(_png(b"v2"))
        self.assertEqual(self.add("v1b.ferrodesign", "pack-a", "1.1.0", "--preview", str(png2))[0], 0)
        self.assertEqual(self.add("b.ferrodesign", "pack-b", "1.0.0")[0], 0)
        git("add", ".")
        git("commit", "-m", "v2: update pack-a, add pack-b")
        v2_cat = self.catalog()
        self.assertFalse((self.repo / "packages/pack-a-1.0.0.ferrodesign").exists())
        self.assertFalse((self.repo / "assets/pack-a-v1.png").exists())
        self.assertTrue((self.repo / "packages/pack-b-1.0.0.ferrodesign").is_file())

        # Undo restores HEAD~1 catalog and files, deletes pack-b, bumps generated_at strictly higher.
        rc, out, err = self.run_cli(["undo"], sign=True)
        self.assertEqual(rc, 0, err)
        self.assertIn("undid", out.lower())
        restored_cat = self.catalog()
        self.assertGreater(restored_cat["generated_at"], v2_cat["generated_at"])
        self.assertEqual(restored_cat["items"], v1_cat["items"])
        self.assertTrue((self.repo / "packages/pack-a-1.0.0.ferrodesign").is_file())
        self.assertTrue((self.repo / "assets/pack-a-v1.png").is_file())
        self.assertFalse((self.repo / "packages/pack-a-1.1.0.ferrodesign").exists())
        self.assertFalse((self.repo / "packages/pack-b-1.0.0.ferrodesign").exists())
        self.assertFalse((self.repo / "assets/pack-a-v2.png").exists())

        # Flag injection (with =) and invalid rev are refused.
        rc_bad, _, err_bad = self.run_cli(["undo", "--rev=--upload-pack=evil"])
        self.assertEqual(rc_bad, 1)
        self.assertIn("rev", err_bad.lower())

        rc_missing, _, err_missing = self.run_cli(["undo", "--rev", "does-not-exist"])
        self.assertEqual(rc_missing, 1)
        self.assertIn("not found", err_missing.lower())

    def test_preview_prints_local_server_and_ferrocast_store_url(self) -> None:
        self.assertEqual(self.add("p.ferrodesign", "prev-item", "1.0.0", sign=True)[0], 0)
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            rc = store_add.main(["preview", "--repo", str(self.repo), "--port", "9123"])
        self.assertEqual(rc, 0, err.getvalue())
        self.assertIn("FERROCAST_STORE_URL=http://127.0.0.1:9123/store-catalog.json", out.getvalue())
        self.assertIn("127.0.0.1", out.getvalue())

        # Invalid port refused.
        out2, err2 = io.StringIO(), io.StringIO()
        with redirect_stdout(out2), redirect_stderr(err2):
            rc2 = store_add.main(["preview", "--repo", str(self.repo), "--port", "70000"])
        self.assertEqual(rc2, 1)
        self.assertIn("port", err2.getvalue().lower())


class StoreWorkflowAndVerifyEdgeCasesTest(StoreBase):
    """Covers ferrocast-store CI workflow contract and disk/schema verification edges."""

    def test_store_ci_workflow_covers_signature_size_hashes_schema_and_core_design(self) -> None:
        ci_path = TOOLS_DIR / "store-ci.yml"
        if not ci_path.is_file():
            alt_path = REPO_ROOT / ".github" / "workflows" / "catalog.yml"
            if alt_path.is_file():
                ci_path = alt_path
        self.assertTrue(ci_path.is_file(), "tools/store-ci.yml or .github/workflows/catalog.yml must exist")
        text = ci_path.read_text(encoding="utf-8")

        self.assertIn("push:", text)
        self.assertIn("pull_request:", text)
        self.assertIn("contents: read", text)
        self.assertIn("ubuntu-24.04", text)
        self.assertIn("python3 tools/store-add.py verify", text)
        self.assertNotIn("--no-sig", text)
        self.assertIn("STORE_BACKUP_PUBLIC_KEY", text)
        self.assertIn("2097152", text)
        self.assertIn("1572864", text)
        self.assertIn("::warning", text)
        self.assertIn("tools/check_previews.py", text)
        self.assertIn("tools.test_store_add", text)

        # Ensure GitHub expressions are bound via env vars, never directly interpolated in run: blocks.
        in_run_block = False
        run_indent = 0
        for line in text.splitlines():
            stripped = line.lstrip()
            indent = len(line) - len(stripped)
            if in_run_block:
                if stripped and not stripped.startswith("#") and indent <= run_indent:
                    in_run_block = False
                else:
                    self.assertNotIn("${{", line, f"unsafe expression in run block: {line}")
                    continue
            if re.match(r"^\s*run:\s*\|", line):
                in_run_block = True
                run_indent = indent
            elif re.match(r"^\s*run:\s*\S", line):
                self.assertNotIn("${{", line, f"unsafe inline expression in run line: {line}")

    def test_verify_fails_on_core_item_without_preview_design(self) -> None:
        pack = _make_ferrodesign_bytes(design_id="builtin.no-preview", built_in=False, branded=False)
        pkg_rel = "packages/builtin.no-preview-1.0.0.ferrodesign"
        (self.repo / "packages").mkdir(exist_ok=True)
        (self.repo / pkg_rel).write_bytes(pack)

        cat = _base_catalog(generated_at=2000)
        cat["items"].append(
            {
                "id": "builtin.no-preview",
                "kind": "alert",
                "title": "No Preview",
                "summary": "Core item missing preview.design.",
                "version": "1.0.0",
                "creator_id": "ferrocast",
                "core": True,
                "schema_version": 1,
                "tags": ["alert"],
                "license": "MIT",
                "sandboxed": False,
                "featured": False,
                "created_at": 2000,
                "updated_at": 2000,
                "package": {
                    "format": "ferrodesign",
                    "url": pkg_rel,
                    "sha256": hashlib.sha256(pack).hexdigest(),
                    "size": len(pack),
                },
                "assets": [],
                "stats": {"installs": 0, "rating_avg": 0.0, "rating_count": 0},
                "preview": {
                    "palette": ["#111111", "#222222", "#ff5500"],
                    "style": "minimal",
                    "motion": "still",
                },
            }
        )
        (self.repo / "store-catalog.json").write_bytes(store_add.catalog_bytes(cat))

        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            rc = store_add.main(["verify", "--repo", str(self.repo), "--no-sig"])
        self.assertEqual(rc, 1)
        self.assertIn("preview.design", err.getvalue())

    def test_verify_fails_on_package_or_asset_sha256_mismatch(self) -> None:
        png = self.src / "preview.png"
        png.write_bytes(_png(b"ci-test"))
        self.assertEqual(self.add("p.ferrodesign", "hash-check", "1.0.0", "--preview", str(png))[0], 0)

        # Corrupt package byte -> verify fails on sha256 mismatch (same length).
        pkg_path = self.repo / "packages/hash-check-1.0.0.ferrodesign"
        orig_pkg = pkg_path.read_bytes()
        tampered_pkg = bytes([orig_pkg[0] ^ 0xFF]) + orig_pkg[1:]
        pkg_path.write_bytes(tampered_pkg)

        out1, err1 = io.StringIO(), io.StringIO()
        with redirect_stdout(out1), redirect_stderr(err1):
            rc1 = store_add.main(["verify", "--repo", str(self.repo), "--no-sig"])
        self.assertEqual(rc1, 1)
        self.assertIn("sha256", err1.getvalue().lower())
        pkg_path.write_bytes(orig_pkg)

        # Corrupt asset byte -> verify fails on sha256 mismatch.
        asset_path = self.repo / "assets/hash-check-preview.png"
        orig_asset = asset_path.read_bytes()
        asset_path.write_bytes(orig_asset[:-1] + bytes([orig_asset[-1] ^ 0xFF]))

        out2, err2 = io.StringIO(), io.StringIO()
        with redirect_stdout(out2), redirect_stderr(err2):
            rc2 = store_add.main(["verify", "--repo", str(self.repo), "--no-sig"])
        self.assertEqual(rc2, 1)
        self.assertIn("sha256", err2.getvalue().lower())

    def test_verify_enforces_schema_bounds_and_size_warning_threshold(self) -> None:
        self.assertEqual(self.add("p.ferrodesign", "schema-check", "1.0.0")[0], 0)
        cat = self.catalog()
        cat["items"][0]["schema_version"] = store_add.MAX_DESIGN_SCHEMA + 1
        (self.repo / "store-catalog.json").write_bytes(store_add.catalog_bytes(cat))

        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            rc = store_add.main(["verify", "--repo", str(self.repo), "--no-sig"])
        self.assertEqual(rc, 1)
        self.assertIn("schema_version", err.getvalue())

        warn_err = io.StringIO()
        with redirect_stderr(warn_err):
            store_add.warn_if_catalog_large(store_add.WARN_CATALOG_BYTES)
        self.assertIn("WARNING", warn_err.getvalue())

    def test_schema5_widget_custom_code_and_html_comment_desync_validation(self) -> None:
        goal_design = {
            "schema": 5,
            "id": "goal-custom",
            "name": "Goal Custom",
            "description": "Custom HTML goal widget",
            "tags": {"style": "tech", "motion": "smooth"},
            "pro": False,
            "built_in": False,
            "branded": False,
            "origin": {"type": "scratch", "from": None},
            "kind": "widget",
            "content": {
                "widget": "goal",
                "w": 420,
                "h": 80,
                "style": {"variant": "clean_glass"},
                "config": {
                    "custom": {
                        "enabled": True,
                        "html": "<div>{title}: {current}/{target} ({percent}%) {badge}</div>",
                        "css": ".box { color: #ffffff; }",
                        "fields": [{"key": "badge", "label": "Badge", "type": "text", "default": "LIVE"}],
                        "field_values": {"badge": "SUB"},
                    }
                },
            },
        }
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
            zf.writestr(
                "manifest.json",
                json.dumps(
                    {
                        "format": "ferrodesign",
                        "version": 1,
                        "app_version": "4.2.0",
                        "created_at": 0,
                        "name": "Goal Custom",
                        "kind": "widget",
                        "designs": 1,
                        "files": {},
                    }
                ),
            )
            zf.writestr("designs/1.json", json.dumps(goal_design))

        rc, _, err = self.add("goal-ok.ferrodesign", "goal-custom", "1.0.0", pack=buf.getvalue())
        self.assertEqual(rc, 0, err)

        # Bad <script> inside schema-5 widget config.custom.html is refused.
        bad_script = _patch_zip_entry(
            buf.getvalue(),
            "designs/1.json",
            lambda raw: raw.replace(b"{badge}", b"<script>evil()</script>"),
        )
        rc_s, _, err_s = self.add("goal-script.ferrodesign", "goal-bad-script", "1.0.0", pack=bad_script)
        self.assertEqual(rc_s, 1)
        self.assertIn("<script>", err_s.lower())

        # Custom field colliding with widget built-in var (`current` on goal) is refused.
        bad_field = _patch_zip_entry(
            buf.getvalue(),
            "designs/1.json",
            lambda raw: raw.replace(b'"badge"', b'"current"'),
        )
        rc_f, _, err_f = self.add("goal-field.ferrodesign", "goal-bad-field", "1.0.0", pack=bad_field)
        self.assertEqual(rc_f, 1)
        self.assertIn("invalid custom field key", err_f.lower())

        # HTML comments anywhere in custom HTML are refused.
        for bad_comment in (
            "<!--><script>alert(1)</script>",
            "<!-- ok --!><b>{name}</b>",
            "<!-- note --><p>{name}</p>",
            "<!----><div>{name}</div>",
        ):
            bad_alert = _make_ferroalert_bytes(html=bad_comment)
            rc_c, _, err_c = self.add("comment.ferroalert", "bad-comment", "1.0.0", pack=bad_alert)
            self.assertEqual(rc_c, 1, bad_comment)
            self.assertIn("comment", err_c.lower())

    def test_html5_whitespace_desync_and_url_css_comments_are_rejected(self) -> None:
        for bad_html in (
            "<div title=\u00a0\"><style>body{content:'/*';background:url('https://evil.test/ping.png');content:'*/'}</style><script>alert(1)</script><span a=\">",
            "<div title=\u000b\"><script>alert(1)</script><span a=\">",
            "<div title=\u00a0x onclick=alert(1)></div>",
            "<script\x0c>alert(1)</script>",
            "<style></stylex>.a{background:url(https://evil.example/a.png)}</style>",
            '<div style="x:<!--url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png);y:*/)"></div>',
            '<style>body{content:"\\61\n/*";background:url(https://evil.test/ping.png);content:"*/"}</style>',
            # Security review findings 1, 2, 3:
            '<!--><svg><style>@font-face{font-family:a;src:ur<use>x</use>l(https://fonts.gstatic.com/s/roboto/v30/KFOmCnqEu92Fr1Mu4mxK.woff2)}body{font-family:a;background:ur<use>x</use>l(https://example.com/x.png)}</style></svg><!-- -->',
            '<!--><svg><style><g>body{background:{a|default:ur}{b|default:l(https://example.com/x.png)}}</g></style></svg><!-- -->',
            '<svg><style>@font-face{font-family:a;src:ur<use>x</use>l(https://fonts.gstatic.com/x.woff2)}</style></svg>',
            '<svg><style><g>body{background:{a|default:ur}{b|default:l(https://example.com/x.png)}}</g></style></svg>',
            '<div><style>.a{color:red}</style></div>',
            '<style>.a{content:"\\3c/style><script>alert(1)</script>"}</style>',
            '<svg width="100" height="100"><rect width="100" height="100" mask="url(https://example.com/x.png)" filter="url(https://example.com/x.svg#f)" cursor="url(https://example.com/c.png), auto"/></svg>',
            '<svg><rect mask="image-set(\'https://example.com/x.png\' 1x)"/></svg>',
            '<svg><rect fill="u\\72l(https://example.com/x.png)"/></svg>',
            '<div style="background:&#117;rl(https://example.com/x.png)"></div>',
            '<div style="background:&#117rl(https://example.com/x.png)"></div>',
        ):
            with self.assertRaises(store_add.ValidationError, msg=repr(bad_html)):
                store_add.check_custom_html("Default", bad_html, set())

        for bad_css in (
            # Round-1 unquoted url( + comment bypass payloads
            "a{background:url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png)*/}",
            "a{background:url(data:image/png;base64,AAA /* ) ; background: url(https://evil.test/ping.png) */)}",
            "a{content:'x\r';/*';background:url(https://evil.test/ping.png);content:'*/'}",
            r"a{background:u\72l(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png);/* */}",
            r"a{background:\75rl(data:image/png;base64,AA/*);background:url(https://evil.test/ping.png)/* */}",
            r'body{x:#url(data:image/png;base64,AAA")/*");background:url(https://evil.test/ping.png);y:/**/}',
            r'body{x:@url(data:image/png;base64,AAA")/*");background:url(https://evil.test/ping.png);y:/**/}',
            # Required explicit negative tests
            r"u\72l(https://x)",
            "url(data:image/png;/*);background:url(https://x);b:url(*/)",
            # Round-2 payloads
            "body{x:<!--url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png);y:*/)}",
            "<!--url(data:image/png;base64,AAA/*){}body{background:url(https://evil.test/ping.png)}a{x:*/}",
            "body{x:\u00a0url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png);y:*/)}",
            "body{x:\u00a9url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png);y:*/)}",
            'body{content:"\\61\n/*";background:url(https://evil.test/ping.png);content:"*/"}',
            'body{content:"\\61\r/*";background:url(https://evil.test/ping.png);content:"*/"}',
            'body{content:"\\61\r\n/*";background:url(https://evil.test/ping.png);content:"*/"}',
            'body{content:"\\61\x0c/*";background:url(https://evil.test/ping.png);content:"*/"}',
            # Trailing backslash / unclosed comment
            "a{x:\\",
            "a{/* unclosed",
            # Case-insensitive blocklist checks
            "@IMPORT 'x.css';",
            "div{background:URL(https://evil.test/p.png)}",
            "div{background:ImAgE-sEt('https://evil.test/a.png' 1x)}",
            "div{src:SrC('https://evil.test/a.woff2')}",
            "div{width:ExPrEsSiOn(alert(1))}",
            "div{background:url(JaVaScRiPt:alert(1))}",
            "div{-MoZ-bInDiNg:url(data:image/png;base64,AAA)}",
            "div{BeHaViOr:url(data:image/png;base64,AAA)}",
        ):
            with self.assertRaises(store_add.ValidationError, msg=bad_css):
                store_add.check_css("style", bad_css)

        # Canonicalizable safe CSS (comments, escapes, 4.1 designs) passes and returns canonical form.
        self.assertEqual(store_add.check_css_canonical("style", "a{/* comment */color:red}"), "a{color:red}")
        self.assertEqual(store_add.check_css_canonical("style", r'a{content:"\2022"}'), 'a{content:"•"}')
        self.assertEqual(
            store_add.check_css_canonical("style", 'a{background:url("data:image/png;base64,AAA" /* comment */)}'),
            'a{background:url("data:image/png;base64,AAA" )}',
        )
        for stripped in (
            r"a{x:\/*;background:url(https://evil.test/ping.png);y:*/}",
            r"a{x:\\/*;background:url(https://evil.test/ping.png);y:*/}",
            'body{content:"\\a\n/*";background:url(https://evil.test/ping.png);content:"*/"}',
        ):
            out = store_add.check_css_canonical("style", stripped)
            self.assertNotIn("evil.test", out)
            self.assertNotIn("url(", out)

        rewind_css = r'.fa-text::before{content:"PLAY \25B6\00a0\00a0SP 00:00:12"}'
        kanban_css = r'.fa-text::before{content:"L\A I\A V\A E"}'
        self.assertEqual(
            store_add.check_css_canonical("style", rewind_css),
            '.fa-text::before{content:"PLAY ▶\u00a0\u00a0SP 00:00:12"}',
        )
        self.assertEqual(
            store_add.check_css_canonical("style", kanban_css),
            '.fa-text::before{content:"L\nI\nV\nE"}',
        )

        # Custom HTML canonicalization keeps valid SVG url(#id) & rewrites <style>/style="".
        canon_html = store_add.canonicalize_custom_html(
            "Default",
            '<style>.a{/* x */content:"PLAY \\25B6"}</style><div style="/* y */content:&quot;L\\A I\\A V\\A E&quot;;color:red"><svg><rect clip-path="url(#c1)"/></svg></div>',
            set(),
        )
        self.assertIn('.a{content:"PLAY ▶"}', canon_html)
        self.assertIn('style="content:&quot;L\nI\nV\nE&quot;;color:red"', canon_html)
        self.assertIn('clip-path="url(#c1)"', canon_html)

        store_add.check_css("style", 'a{background:url("data:image/png;base64,AAA");content:"•"}')
        # Built-in design with 4.1 escape CSS passes validate_design_object and canonicalizes in-place.
        plain_zip = _make_ferrodesign_bytes(
            design_id="builtin.plain-css",
            built_in=True,
            css=r"/* v4.1 */ .card { color: #eef0f4; content: 'PLAY \25B6\00a0\00a0SP 00:00:12'; }",
        )
        with zipfile.ZipFile(io.BytesIO(plain_zip), "r") as zf:
            plain_builtin = json.loads(zf.read("designs/1.json").decode("utf-8"))
        store_add.validate_design_object(plain_builtin, allow_builtin=True)
        layer_css = plain_builtin["content"]["scenes"][0]["layers"][0]["config"]["css"]
        self.assertEqual(layer_css, " .card { color: #eef0f4; content: 'PLAY ▶\u00a0\u00a0SP 00:00:12'; }")

        # validate_variation also rewrites CSS and HTML to canonical form in-place.
        alert_doc = json.loads(
            _make_ferroalert_bytes(
                html='<style>.k{/* x */content:"L\\A I\\A V\\A E"}</style><div style="/* y */color:red">{name}</div>',
                css=r'/* old */ .card { content: "\2022"; }',
            ).decode("utf-8")
        )
        store_add.validate_variation(alert_doc["variations"][0])
        self.assertEqual(alert_doc["variations"][0]["css"], ' .card { content: "•"; }')
        self.assertEqual(
            alert_doc["variations"][0]["html"],
            '<style>.k{content:"L\nI\nV\nE"}</style><div style="color:red">{name}</div>',
        )

        # Comment token boundaries & <! / <? markup splice rejections.
        self.assertEqual(
            store_add.check_css_canonical("style", ".card{font-family:Open/**/Sans}"),
            ".card{font-family:Open Sans}",
        )
        self.assertEqual(
            store_add.check_css_canonical("style", "a{margin:1px/**/2px}"),
            "a{margin:1px 2px}",
        )
        for bad_decl in (
            '<<!x>img src="https://example.com/p.png">',
            '<<!x>script>alert(1)</script>',
            '<?xml version="1.0"?>',
        ):
            with self.assertRaises(store_add.ValidationError, msg=bad_decl):
                store_add.check_custom_html("Default", bad_decl, set())
        self.assertEqual(store_add.canonicalize_custom_html("Default", "a < b", set()), "a < b")

    def test_edit_contradictory_flags_sync_bad_schema_and_verify_invalid_sig_utf8(self) -> None:
        self.assertEqual(self.add("p.ferrodesign", "edit-flags", "1.0.0", "--tags", "retro")[0], 0)
        before = (self.repo / "store-catalog.json").read_bytes()
        rc_e, _, err_e = self.run_cli(["edit", "edit-flags", "--tags", "bold", "--clear-tags"])
        self.assertEqual(rc_e, 1)
        self.assertIn("cannot combine", err_e.lower())
        self.assertEqual((self.repo / "store-catalog.json").read_bytes(), before)

        # sync-builtins refuses invalid non-int schema_version on exported item.
        exp_dir = self.root / "exp_bad_sv"
        _write_export_folder(exp_dir, [("builtin.bad-sv", "theme", "Bad SV", _make_ferrodesign_bytes(design_id="builtin.bad-sv"))])
        exp_cat = json.loads((exp_dir / "store-catalog.json").read_text("utf-8"))
        exp_cat["items"][0]["schema_version"] = "4"
        (exp_dir / "store-catalog.json").write_text(json.dumps(exp_cat), encoding="utf-8")
        rc_sv, _, err_sv = self.run_cli(["sync-builtins", str(exp_dir)])
        self.assertEqual(rc_sv, 1)
        self.assertIn("schema_version", err_sv)

        # verify cleanly refuses non-UTF-8 .sig bytes without traceback.
        (self.repo / "store-catalog.json.sig").write_bytes(b"\xff\xfe\xfd")
        out_v, err_v = io.StringIO(), io.StringIO()
        with redirect_stdout(out_v), redirect_stderr(err_v):
            rc_v = store_add.main(["verify", "--repo", str(self.repo)])
        self.assertEqual(rc_v, 1)
        self.assertIn("utf-8", err_v.getvalue().lower())
        self.assertNotIn("Traceback", err_v.getvalue())

    def test_preview_missing_sig_warns_and_serve_binds_loopback(self) -> None:
        self.assertEqual(self.add("p.ferrodesign", "srv-item", "1.0.0")[0], 0)
        servers: list[tuple] = []

        class FakeServer:
            def __init__(self, addr, _handler):
                servers.append(addr)

            def serve_forever(self):
                raise KeyboardInterrupt()

            def server_close(self):
                servers.append(("closed",))

        out, err = io.StringIO(), io.StringIO()
        with mock.patch.object(store_add.http.server, "ThreadingHTTPServer", side_effect=FakeServer):
            with redirect_stdout(out), redirect_stderr(err):
                rc = store_add.main(["preview", "--repo", str(self.repo), "--port", "9444", "--serve"])
        self.assertEqual(rc, 0)
        self.assertIn("WARNING", err.getvalue())
        self.assertEqual(servers, [("127.0.0.1", 9444), ("closed",)])

    @unittest.skipUnless(_cargo_tauri_available(), "cargo tauri signer not installed")
    def test_verify_accepts_backup_pubkey_alongside_primary_and_rejects_malformed_second_key(self) -> None:
        key_dir = self.root / "dual_keys"
        key_dir.mkdir()
        env = os.environ.copy()
        cargo_bin = os.path.expanduser("~/.cargo/bin")
        env["PATH"] = f"{cargo_bin}{os.pathsep}{env.get('PATH', '')}"
        env["CI"] = "true"
        env["TAURI_SIGNING_PRIVATE_KEY_PASSWORD"] = "ephemeral-pw"
        for name in ("primary.key", "backup.key"):
            gen = subprocess.run(
                ["cargo", "tauri", "signer", "generate", "-p", "ephemeral-pw", "-w", str(key_dir / name)],
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(gen.returncode, 0, gen.stderr)

        pack = self.src / "dual.ferrodesign"
        pack.write_bytes(_make_alert_design_bytes(design_id="dual-pack", schema=4))
        with mock.patch.dict(os.environ, {"TAURI_SIGNING_PRIVATE_KEY_PASSWORD": "ephemeral-pw"}):
            out_a, err_a = io.StringIO(), io.StringIO()
            with redirect_stdout(out_a), redirect_stderr(err_a):
                rc_a = store_add.main(
                    [
                        "add",
                        str(pack),
                        "--repo",
                        str(self.repo),
                        "--key",
                        str(key_dir / "backup.key"),
                        "--id",
                        "dual-pack",
                        "--title",
                        "Dual Pack",
                        "--summary",
                        "Signed with backup key",
                        "--version",
                        "1.0.0",
                    ]
                )
            self.assertEqual(rc_a, 0, err_a.getvalue())

        p_pub = str(key_dir / "primary.key.pub")
        b_pub = str(key_dir / "backup.key.pub")
        out_v, err_v = io.StringIO(), io.StringIO()
        with redirect_stdout(out_v), redirect_stderr(err_v):
            rc_v = store_add.main(["verify", "--repo", str(self.repo), "--pubkey", p_pub, "--pubkey", b_pub])
        self.assertEqual(rc_v, 0, err_v.getvalue())
        self.assertIn("verified", out_v.getvalue().lower())

        # Malformed second key must fail verification even when the first key matches.
        out_m, err_m = io.StringIO(), io.StringIO()
        with redirect_stdout(out_m), redirect_stderr(err_m):
            rc_m = store_add.main(["verify", "--repo", str(self.repo), "--pubkey", b_pub, "--pubkey", "not-valid-b64"])
        self.assertEqual(rc_m, 1)
        self.assertIn("public key", err_m.getvalue().lower())

    def test_rejects_non_core_builtin_ids_and_mismatched_core_preview_design_kind(self) -> None:
        pack = _make_ferrodesign_bytes(design_id="community-pack")
        rc_cmd, _, err_cmd = self.add("comm.ferrodesign", "builtin.spoof-pack", "1.0.0", pack=pack)
        self.assertEqual(rc_cmd, 1)
        self.assertIn("builtin.", err_cmd.lower())
        self.assertEqual(self.catalog()["items"], [])

        # Direct catalog validation also rejects non-core items with `builtin.*` ids.
        self.assertEqual(self.add("comm-ok.ferrodesign", "comm-ok", "1.0.0", pack=pack)[0], 0)
        spoof_cat = self.catalog()
        spoof_cat["items"][0]["id"] = "builtin.spoof-pack"
        with self.assertRaises(store_add.ValidationError) as ctx_spoof:
            store_add.validate_catalog(spoof_cat, store_dir=str(self.repo), verify_disk_files=False)
        self.assertIn("builtin.", str(ctx_spoof.exception).lower())

        # Valid core item pairs (theme->theme, alert->alert, widget->widget, overlay->scene) pass;
        # every mismatched pair is rejected.
        def _core_design(design_id: str, design_kind: str) -> dict:
            if design_kind == "alert":
                content: dict = {
                    "events": {
                        "follow": {
                            "variations": [
                                {
                                    "id": "f0",
                                    "name": "Every follow",
                                    "condition": None,
                                    "priority": 0,
                                    "look": {"media": {"kind": "none", "ref": None}, "css": ""},
                                }
                            ]
                        }
                    }
                }
            elif design_kind == "theme":
                content = {"scenes": [{"key": "in_game", "name": "In game", "width": 1920, "height": 1080, "layers": []}]}
            elif design_kind == "scene":
                content = {"key": "in_game", "name": "In game", "width": 1920, "height": 1080, "layers": []}
            else:
                content = {"widget": "label", "w": 300, "h": 80, "style": {}, "config": {}}
            return {
                "schema": 1,
                "id": design_id,
                "name": "Core Design",
                "description": "Core",
                "tags": {"style": "tech", "motion": "smooth"},
                "built_in": True,
                "branded": False,
                "origin": {"type": "built_in", "from": None},
                "kind": design_kind,
                "content": content,
            }

        valid_pairs = {
            "theme": "theme",
            "alert": "alert",
            "widget": "widget",
            "overlay": "scene",
        }
        pkg_rel = spoof_cat["items"][0]["package"]["url"]
        pkg_meta = spoof_cat["items"][0]["package"]
        for item_kind, expected_design_kind in valid_pairs.items():
            for design_kind in ("theme", "alert", "widget", "scene"):
                item_id = f"builtin.core-{item_kind}"
                cat = _base_catalog()
                cat["items"].append(
                    {
                        "id": item_id,
                        "kind": item_kind,
                        "title": "Core Test",
                        "summary": "Core summary.",
                        "version": "1.0.0",
                        "creator_id": "ferrocast",
                        "core": True,
                        "schema_version": 1,
                        "tags": ["core"],
                        "license": "Proprietary",
                        "sandboxed": False,
                        "featured": False,
                        "created_at": 1000,
                        "updated_at": 1000,
                        "package": dict(pkg_meta, url=pkg_rel),
                        "assets": [],
                        "stats": {"installs": 0, "rating_avg": 0.0, "rating_count": 0},
                        "preview": {
                            "palette": ["#101216", "#33d4ff", "#ffa424"],
                            "style": "tech",
                            "motion": "smooth",
                            "design": _core_design(item_id, design_kind),
                        },
                    }
                )
                if design_kind == expected_design_kind:
                    store_add.validate_catalog(cat, store_dir=str(self.repo), verify_disk_files=False)
                else:
                    with self.assertRaises(store_add.ValidationError, msg=f"{item_kind} vs {design_kind}") as ctx_k:
                        store_add.validate_catalog(cat, store_dir=str(self.repo), verify_disk_files=False)
                    self.assertIn("kind", str(ctx_k.exception).lower())

        # Core plugin items are rejected.
        core_plugin = {
            **copy.deepcopy(spoof_cat["items"][0]),
            "id": "builtin.core-plugin",
            "kind": "plugin",
            "creator_id": "ferrocast",
            "core": True,
            "plugin_kind": "effect",
            "plugin_id": "com.ferrocast.corefx",
            "package": {**spoof_cat["items"][0]["package"], "format": "ferroplugin"},
        }
        plugin_cat = _base_catalog()
        plugin_cat["items"].append(core_plugin)
        with self.assertRaises(store_add.ValidationError) as ctx_p:
            store_add.validate_catalog(plugin_cat, store_dir=str(self.repo), verify_disk_files=False)
        self.assertIn("plugin", str(ctx_p.exception).lower())

        # sync-builtins also refuses mismatched preview.design.kind on exported core item.
        exp_dir = self.root / "exp_bad_kind"
        _write_export_folder(
            exp_dir,
            [("builtin.bad-kind", "overlay", "Bad Kind", _make_ferrodesign_bytes(design_id="builtin.bad-kind", kind="theme"))],
        )
        rc_sync, _, err_sync = self.run_cli(["sync-builtins", str(exp_dir)])
        self.assertEqual(rc_sync, 1)
        self.assertIn("kind", err_sync.lower())

    def test_ed25519_decodepoint_rejects_noncanonical_zero_with_sign_bit_1(self) -> None:
        q = store_add._ED25519_Q
        for y in (1, q - 1):
            canon = bytearray(y.to_bytes(32, "little"))
            pt = store_add._ed_decodepoint(bytes(canon))
            self.assertIsNotNone(pt)
            self.assertEqual(pt[0], 0)

            non_canon = bytearray(canon)
            non_canon[31] |= 0x80
            self.assertIsNone(
                store_add._ed_decodepoint(bytes(non_canon)),
                f"non-canonical y={y} with sign bit 1 must be rejected",
            )

        # verify_store_signature must reject a forged signature using non-canonical y=1, sign=1.
        forged_point = bytearray((1).to_bytes(32, "little"))
        forged_point[31] |= 0x80
        pub_raw = b"Ed" + b"\x01" * 8 + bytes(forged_point)
        pub_b64 = base64.b64encode(
            ("untrusted comment: forged pub\n" + base64.b64encode(pub_raw).decode("ascii") + "\n").encode("utf-8")
        ).decode("ascii")
        sig_bin = b"Ed" + b"\x01" * 8 + bytes(forged_point) + (0).to_bytes(32, "little")
        gsig = bytes(forged_point) + (0).to_bytes(32, "little")
        sig_text = (
            "untrusted comment: forged sig\n"
            + base64.b64encode(sig_bin).decode("ascii")
            + "\ntrusted comment: timestamp:1796000000\tfile:store-catalog.json\n"
            + base64.b64encode(gsig).decode("ascii")
            + "\n"
        )
        sig_b64 = base64.b64encode(sig_text.encode("utf-8")).decode("ascii")
        with self.assertRaises(store_add.ValidationError):
            store_add.verify_store_signature(b"{}", sig_b64, [pub_b64])

    def test_rust_const_lookup_handles_cloud_catalog_moved_constants(self) -> None:
        fake_design = self.root / "design.rs"
        fake_catalog = self.root / "store_catalog.rs"
        fake_design.write_text(
            "\n".join(
                [
                    'pub const STORE_CATALOG_KEY: &str = "TESTKEY";',
                    "pub const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;",
                    "pub const MAX_SIG_BYTES: usize = 4 * 1024;",
                    "pub const MAX_CREATORS: usize = 500;",
                    "pub const MAX_ITEMS: usize = 1_000;",
                ]
            ),
            encoding="utf-8",
        )
        fake_catalog.write_text(
            "pub use ferrocast_core::design::{MAX_CATALOG_BYTES, MAX_CREATORS, MAX_ITEMS, MAX_SIG_BYTES, STORE_CATALOG_KEY};\n"
            "pub const MAX_ALERT_PACKAGE_BYTES: usize = 512 * 1024;\n",
            encoding="utf-8",
        )
        self.assertEqual(_rust_const_any((fake_design, fake_catalog), "MAX_CATALOG_BYTES"), 2 * 1024 * 1024)
        self.assertEqual(_rust_const_any((fake_design, fake_catalog), "MAX_SIG_BYTES"), 4 * 1024)
        self.assertEqual(_rust_const_any((fake_design, fake_catalog), "MAX_CREATORS"), 500)
        self.assertEqual(_rust_const_any((fake_design, fake_catalog), "MAX_ITEMS"), 1_000)
        self.assertEqual(_rust_const_any((fake_design, fake_catalog), "MAX_ALERT_PACKAGE_BYTES"), 512 * 1024)


if __name__ == "__main__":
    unittest.main()
