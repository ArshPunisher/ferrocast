#!/usr/bin/env python3
"""Manage and sign Ferrocast's Community Theme Store catalog (`store-catalog.json`).

Modelled on `tools/catalog-add.py`, for the `ferrocast-store` repository:
  python3 tools/store-add.py add <pack.{ferrodesign,ferroalert}> --id ... --title ...
  python3 tools/store-add.py remove <id>
  python3 tools/store-add.py curate [--feature ID]... [--drop-asset ID:NAME]...
  python3 tools/store-add.py list

Every run validates the full catalog (and referenced packages/assets on disk) using
the same security, format, size, sandbox, and metadata rules enforced by Ferrocast's
engine (`crates/engine/src/store_catalog.rs`). Mutating runs bump `generated_at`
monotonically, sign `store-catalog.json` via `cargo tauri signer sign`, never push,
and print the exact git commands to run. Python standard library only.
"""

from __future__ import annotations

import argparse
import base64
import contextlib
import copy
import errno
import functools
import hashlib
import html as html_lib
import html.entities
import http.server
import io
import ipaddress
import json
import math
import os
import pathlib
import posixpath
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.parse
import zipfile
from typing import Any, Callable, Iterator

try:  # POSIX: lock the store directory itself. Windows has no `fcntl`.
    import fcntl
except ImportError:  # pragma: no cover - Windows
    fcntl = None  # type: ignore[assignment]

DEFAULT_STORE_DIR = str(pathlib.Path(__file__).resolve().parents[2] / "ferrocast-store")
DEFAULT_KEY_PATH = str(pathlib.Path(__file__).resolve().parents[2] / "secrets" / "catalog.key")
CATALOG_FILENAME = "store-catalog.json"
SIGNATURE_FILENAME = "store-catalog.json.sig"

# Hard bounds mirrored from `crates/engine/src/store_catalog.rs` and dependencies.
MAX_CATALOG_BYTES = 2 * 1024 * 1024
WARN_CATALOG_BYTES = 3 * 512 * 1024
MAX_SIG_BYTES = 4 * 1024
MAX_CREATORS = 500
MAX_ITEMS = 1_000
MAX_PULLED = 1_000
MAX_REVOKED_KEYS = 64
MAX_DESIGN_PACKAGE_BYTES = 100 * 1024 * 1024
MAX_ALERT_PACKAGE_BYTES = 512 * 1024
MAX_PLUGIN_PACKAGE_BYTES = 2 * 1024 * 1024
MAX_ASSET_BYTES = 10 * 1024 * 1024
MAX_TAGS_PER_ITEM = 8
MAX_ABILITIES_PER_ITEM = 16
MAX_ASSETS_PER_ITEM = 16

DEFAULT_ALERT_ID = "builtin.sparky-peeks"
STORE_CATALOG_KEY = (
    "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEI4MjM2NjA3NEY3MzlGMkUKUldRdW4zTlBCMllqdUxDa2VGd2t3WERqcjBCYktIaGZDTGE5MllaMTVkN0NiUm1vNnladmd4ak8K"
)
STORE_CATALOG_BACKUP_KEY = (
    "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEI1QjFGMkMxQTJENjk2QzUKUldURmx0YWl3Zkt4dFpicjYvR0xWM1UvZU1laERTVGxaV1lsRUtYUjRSSE5wSjk0V1BCb3hadSsK"
)
DEFAULT_PUBLIC_KEYS = tuple(k for k in (STORE_CATALOG_KEY, STORE_CATALOG_BACKUP_KEY) if k)

# `.ferrodesign` archive bounds (`crates/store/src/designfile.rs`, `crates/core/src/design.rs`).
MAX_DESIGN_SCHEMA = 6
MAX_DESIGN_ENTRIES = 300
MAX_DESIGN_UNPACKED_BYTES = 400 * 1024 * 1024
MAX_DESIGN_JSON_BYTES = 2 * 1024 * 1024
MAX_DESIGNS_PER_PACK = 10
MAX_DESIGN_MEDIA_BYTES = 50 * 1024 * 1024
MEDIA_KINDS = ("none", "emblem", "image", "video", "graphic")
GRAPHIC_IDS = (
    "spark-buddy",
    "spark-burst",
    "spark-glow",
    "spark-snap",
    "sparky-cheers",
    "sparky-reacts",
    "sparky-peeks",
    "sparky-presents",
)

# `.ferroalert` / variation / CSS sandbox limits (`crates/core/src/{alert,layer,template}.rs`).
MAX_ALERT_VARIATIONS = 20
MAX_WEIGHT = 1_000
MIN_DURATION_MS = 1_000
MAX_DURATION_MS = 60_000
MAX_IN_MS = 3_000
MAX_OUT_MS = 3_000
MAX_TEXT_DELAY_MS = 10_000
MAX_CUSTOM_HTML = 20_000
MAX_CUSTOM_HTML_BYTES = 80_000
MAX_CSS = 20_000
MAX_CUSTOM_FIELDS = 32
MAX_FIELD_KEY_LEN = 40
MAX_FIELD_LABEL_LEN = 80
MAX_FIELD_TEXT_LEN = 500
MAX_SELECT_OPTIONS = 20
MAX_TEMPLATE_CHARS = 2_000

STORE_CATEGORIES = ("theme", "alert", "widget", "overlay", "plugin")
CORE_ITEM_KIND_TO_DESIGN_KIND = {
    "theme": "theme",
    "alert": "alert",
    "widget": "widget",
    "overlay": "scene",
}
PACKAGE_FORMATS = ("ferrodesign", "ferroalert", "ferroplugin")
ALLOWED_CATEGORY_FORMAT = {
    ("theme", "ferrodesign"),
    ("widget", "ferrodesign"),
    ("overlay", "ferrodesign"),
    ("alert", "ferrodesign"),
    ("alert", "ferroalert"),
    ("plugin", "ferroplugin"),
}
STYLE_TAGS = ("minimal", "bold", "retro", "playful", "tech", "cozy")
MOTION_TAGS = ("still", "smooth", "lively", "bouncy")
EVENT_KEYS = {
    "follow",
    "sub",
    "resub",
    "gift",
    "member",
    "bits",
    "kicks",
    "jewels",
    "tip",
    "superchat",
    "raid",
    "redeem",
}
PLUGIN_KINDS = {"effect", "logic", "panel"}
PLUGIN_ACTIONS = {"scene", "show", "hide", "filter", "save_replay", "record", "chat"}

ALLOWED_REMOTE_URL_HOSTS = {
    "github.com",
    "raw.githubusercontent.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "ferrocast.clearcraftlabs.com",
}

ASSET_MIME_TYPES = {
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/gif",
    "audio/mpeg",
    "audio/ogg",
    "audio/wav",
}

EXT_TO_ASSET_MIME = {
    ".png": "image/png",
    ".jpg": "image/jpeg",
    ".jpeg": "image/jpeg",
    ".webp": "image/webp",
    ".gif": "image/gif",
    ".mp3": "audio/mpeg",
    ".ogg": "audio/ogg",
    ".wav": "audio/wav",
}

DESIGN_MEDIA_EXT_MIMES = {
    "png": "image/png",
    "jpg": "image/jpeg",
    "jpeg": "image/jpeg",
    "gif": "image/gif",
    "webp": "image/webp",
    "mp3": "audio/mpeg",
    "ogg": "audio/ogg",
    "wav": "audio/wav",
    "webm": "video/webm",
    "mp4": "video/mp4",
}

RISKY_EXTS = {
    "js",
    "mjs",
    "cjs",
    "html",
    "htm",
    "xhtml",
    "svg",
    "svgz",
    "php",
    "exe",
    "bat",
    "cmd",
    "sh",
    "ps1",
    "wasm",
    "jar",
}

KNOWN_VARS = {
    "name",
    "user",
    "platform",
    "amount",
    "currency",
    "message",
    "months",
    "months_text",
    "tier",
    "gifter",
    "count",
    "count_text",
    "value",
    "unit",
    "viewers",
    "viewers_text",
    "reward",
    "cost",
}

WIDGET_BUILTIN_VARS: dict[str, tuple[str, ...]] = {
    "alerts": (),
    "chat": (),
    "events": (),
    "chat_highlight": ("color",),
    "emote_wall": ("total",),
    "goal": ("title", "kind", "current", "target", "percent", "remaining"),
    "label": ("label",),
    "viewers": ("total", "twitch", "youtube", "kick"),
    "poll": ("question", "total", "closed", "status"),
    "giveaway": ("prize", "keyword", "entries", "winner", "open", "status"),
    "end_credits": ("title", "total"),
    "counter": ("label", "goal", "percent", "remaining", "twitch", "youtube", "kick"),
    "layer": ("text", "label", "time", "title", "artist", "playing"),
}

BANNED_HTML_TAGS = {
    "script",
    "meta",
    "base",
    "form",
    "iframe",
    "frame",
    "frameset",
    "object",
    "embed",
    "link",
    "applet",
    "noscript",
    "noembed",
    "noframes",
    "xmp",
    "plaintext",
    "textarea",
    "title",
    "template",
    "math",
    "foreignobject",
    "use",
    "animate",
    "set",
    "animatemotion",
    "animatetransform",
    "input",
    "button",
    "select",
    "audio",
    "video",
    "source",
    "track",
}

URL_ATTRS = {
    "href",
    "src",
    "xlink:href",
    "poster",
    "data",
    "background",
    "srcset",
    "cite",
    "longdesc",
    "manifest",
    "icon",
}

ALLOWED_HTML_ASSET_HOSTS = {
    "static-cdn.jtvnw.net",
    "yt3.ggpht.com",
    "files.kick.com",
    "cdn.ferrocast.com",
    "cdn.discordapp.com",
    "fonts.gstatic.com",
}

# Always used with `fullmatch`: `$` would also accept a trailing newline ("abc\n").
RE_STORE_ID = re.compile(r"[a-z0-9][a-z0-9._-]{2,79}")
RE_PLUGIN_ID = re.compile(r"[a-z][a-z0-9._-]{2,63}")
RE_TAG = re.compile(r"[a-z0-9-]{1,24}")
RE_ABILITY = re.compile(r"[a-z0-9_.-]{1,40}")
RE_SHA256 = re.compile(r"[0-9a-f]{64}")
RE_FIELD_KEY = re.compile(r"[a-z][a-z0-9_]{0,39}")
RE_DESIGN_ENTRY = re.compile(r"designs/[0-9A-Za-z]{1,8}\.json")
RE_DESIGN_MEDIA = re.compile(r"media/([0-9a-f]{64})\.([a-z0-9]+)")

# How long a mutating run waits for another one on the same store before giving up.
LOCK_WAIT_SECONDS = 30.0


class ValidationError(ValueError):
    """Raised when catalog, package, asset, or creator inputs violate store rules."""


def _is_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def _is_num(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(float(value))


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _reject_constant(name: str) -> Any:
    raise ValidationError(f"JSON contains {name}; only finite numbers are allowed")


def _finite_float(text: str) -> float:
    value = float(text)
    if not math.isfinite(value):
        raise ValidationError(f"JSON number {text} is too large; only finite numbers are allowed")
    return value


def loads_strict(data: bytes | str) -> Any:
    """`json.loads` that refuses NaN, Infinity and numbers that overflow to infinity."""
    if isinstance(data, bytes):
        data = data.decode("utf-8")
    return json.loads(data, parse_constant=_reject_constant, parse_float=_finite_float)


def catalog_bytes(cat: Any) -> bytes:
    """The catalog as compact JSON written to disk (and signed). Non-finite numbers can't be written."""
    try:
        text = json.dumps(cat, separators=(",", ":"), ensure_ascii=False, allow_nan=False)
    except ValueError as err:
        raise ValidationError(f"catalog can't be written as JSON: {err}") from err
    return (text + "\n").encode("utf-8")


def warn_if_catalog_large(size_bytes: int) -> None:
    if size_bytes >= WARN_CATALOG_BYTES:
        mb = size_bytes / (1024 * 1024)
        warn_mb = WARN_CATALOG_BYTES / (1024 * 1024)
        max_mb = MAX_CATALOG_BYTES / (1024 * 1024)
        print(
            f"WARNING: {CATALOG_FILENAME} is {size_bytes} bytes ({mb:.2f} MiB), "
            f"above the {warn_mb:.1f} MiB warning threshold (limit is {max_mb:.1f} MiB).",
            file=sys.stderr,
        )


# Minimal pure-stdlib RFC 8032 Ed25519 + minisign verification (zero external deps).
_ED25519_Q = 2**255 - 19
_ED25519_L = 2**252 + 27742317777372353535851937790883648493
_ED25519_D = (-121665 * pow(121666, _ED25519_Q - 2, _ED25519_Q)) % _ED25519_Q
_ED25519_I = pow(2, (_ED25519_Q - 1) // 4, _ED25519_Q)


def _ed_xrecover(y: int) -> int:
    q = _ED25519_Q
    xx = (y * y - 1) * pow(_ED25519_D * y * y + 1, q - 2, q) % q
    x = pow(xx, (q + 3) // 8, q)
    if (x * x - xx) % q != 0:
        x = (x * _ED25519_I) % q
    if (x * x - xx) % q != 0:
        raise ValidationError("invalid Ed25519 curve point")
    if x % 2 != 0:
        x = q - x
    return x


_ED25519_BY = (4 * pow(5, _ED25519_Q - 2, _ED25519_Q)) % _ED25519_Q
_ED25519_BX = _ed_xrecover(_ED25519_BY)
_ED25519_B = (_ED25519_BX % _ED25519_Q, _ED25519_BY % _ED25519_Q, 1, (_ED25519_BX * _ED25519_BY) % _ED25519_Q)


def _ed_add(p: tuple[int, int, int, int], qp: tuple[int, int, int, int]) -> tuple[int, int, int, int]:
    q = _ED25519_Q
    x1, y1, z1, t1 = p
    x2, y2, z2, t2 = qp
    a = ((y1 - x1) * (y2 - x2)) % q
    b = ((y1 + x1) * (y2 + x2)) % q
    c = (2 * t1 * t2 * _ED25519_D) % q
    d = (2 * z1 * z2) % q
    e = b - a
    f = d - c
    g = d + c
    h = b + a
    return ((e * f) % q, (g * h) % q, (f * g) % q, (e * h) % q)


def _ed_scalarmult(p: tuple[int, int, int, int], e: int) -> tuple[int, int, int, int]:
    res = (0, 1, 1, 0)
    add = p
    while e > 0:
        if e & 1:
            res = _ed_add(res, add)
        add = _ed_add(add, add)
        e >>= 1
    return res


def _ed_decodepoint(b: bytes) -> tuple[int, int, int, int] | None:
    if len(b) != 32:
        return None
    q = _ED25519_Q
    y = int.from_bytes(b, "little") & ((1 << 255) - 1)
    if y >= q:
        return None
    try:
        x = _ed_xrecover(y)
    except ValidationError:
        return None
    if (x == 0) and (b[31] >> 7):
        return None
    if (x & 1) != (b[31] >> 7):
        x = q - x
    if (-x * x + y * y - 1 - _ED25519_D * x * x * y * y) % q != 0:
        return None
    return (x, y, 1, (x * y) % q)


def _ed_encodepoint(p: tuple[int, int, int, int]) -> bytes:
    q = _ED25519_Q
    x, y, z, _ = p
    zi = pow(z, q - 2, q)
    xp = (x * zi) % q
    yp = (y * zi) % q
    b = bytearray(yp.to_bytes(32, "little"))
    b[31] |= (xp & 1) << 7
    return bytes(b)


def _ed25519_verify(pub: bytes, msg: bytes, sig: bytes) -> bool:
    if len(pub) != 32 or len(sig) != 64:
        return False
    a_pt = _ed_decodepoint(pub)
    r_bytes = sig[:32]
    r_pt = _ed_decodepoint(r_bytes)
    if a_pt is None or r_pt is None:
        return False
    s_val = int.from_bytes(sig[32:], "little")
    if s_val >= _ED25519_L:
        return False
    h = int.from_bytes(hashlib.sha512(r_bytes + pub + msg).digest(), "little") % _ED25519_L
    lhs = _ed_encodepoint(_ed_scalarmult(_ED25519_B, s_val))
    rhs = _ed_encodepoint(_ed_add(r_pt, _ed_scalarmult(a_pt, h)))
    return lhs == rhs


def _b64_utf8(raw: str, label: str) -> str:
    try:
        decoded = base64.b64decode(raw.strip(), validate=True)
        return decoded.decode("utf-8")
    except Exception as err:
        raise ValidationError(f"{label}: invalid base64 UTF-8 ({err})") from err


def _parse_minisign_pubkey(key_b64: str) -> tuple[bytes, bytes]:
    text = _b64_utf8(key_b64, "public key")
    lines = [ln for ln in text.splitlines() if ln.strip()]
    if len(lines) != 2 or not lines[0].startswith("untrusted comment:"):
        raise ValidationError("public key: expected minisign public key format")
    try:
        raw = base64.b64decode(lines[1].strip(), validate=True)
    except Exception as err:
        raise ValidationError(f"public key: invalid key payload ({err})") from err
    if len(raw) != 42 or raw[:2] != b"Ed":
        raise ValidationError("public key: unsupported key algorithm or length")
    return raw[2:10], raw[10:42]


def _parse_minisign_sig(sig_b64: str) -> tuple[bytes, bytes, bytes, str, bytes]:
    text = _b64_utf8(sig_b64, "signature")
    lines = [ln for ln in text.splitlines() if ln.strip()]
    if len(lines) != 4 or not lines[0].startswith("untrusted comment:") or not lines[2].startswith("trusted comment: "):
        raise ValidationError("signature: expected minisign signature format")
    try:
        sig_bin = base64.b64decode(lines[1].strip(), validate=True)
        gsig = base64.b64decode(lines[3].strip(), validate=True)
    except Exception as err:
        raise ValidationError(f"signature: invalid base64 payload ({err})") from err
    if len(sig_bin) != 74 or sig_bin[:2] not in (b"ED", b"Ed") or len(gsig) != 64:
        raise ValidationError("signature: unsupported signature algorithm or length")
    trusted_body = lines[2][len("trusted comment: ") :]
    return sig_bin[:2], sig_bin[2:10], sig_bin[10:74], trusted_body, gsig


def _parse_trusted_comment(trusted_body: str) -> tuple[int, str]:
    ts: int | None = None
    fname: str | None = None
    for part in trusted_body.split("\t"):
        if part.startswith("timestamp:"):
            raw_ts = part[len("timestamp:") :].strip()
            if raw_ts.isdigit():
                ts = int(raw_ts)
        elif part.startswith("file:"):
            fname = part[len("file:") :].strip()
    if ts is None or not fname:
        raise ValidationError("signature: trusted comment missing timestamp or file name")
    return ts, fname


def verify_store_signature(
    catalog_raw: bytes,
    sig_text: str,
    pubkeys: list[str] | tuple[str, ...],
    revoked_hashes: list[str] | None = None,
) -> tuple[int, str, str]:
    """Verifies `catalog_raw` against minisign `sig_text` and `pubkeys` -> (timestamp, file, key_hash)."""
    keys_clean = [k.strip() for k in pubkeys if isinstance(k, str) and k.strip()]
    if not keys_clean:
        raise ValidationError("no trusted public keys configured for signature verification")
    parsed_keys = [(k, *_parse_minisign_pubkey(k)) for k in keys_clean]
    alg, sig_key_id, sig_bytes, trusted_body, gsig = _parse_minisign_sig(sig_text)
    ts, fname = _parse_trusted_comment(trusted_body)
    if fname != CATALOG_FILENAME:
        raise ValidationError(f"signature is for '{fname}', not '{CATALOG_FILENAME}'")
    msg = hashlib.blake2b(catalog_raw, digest_size=64).digest() if alg == b"ED" else catalog_raw
    revoked = {h.strip().lower() for h in (revoked_hashes or []) if isinstance(h, str) and h.strip()}

    saw_revoked_match = False
    for key_b64, key_id, pub_bytes in parsed_keys:
        if key_id != sig_key_id:
            continue
        if not _ed25519_verify(pub_bytes, msg, sig_bytes):
            continue
        if not _ed25519_verify(pub_bytes, sig_bytes + trusted_body.encode("utf-8"), gsig):
            continue
        key_hash = sha256_bytes(key_b64.encode("utf-8"))
        if key_hash in revoked:
            saw_revoked_match = True
            continue
        return ts, fname, key_hash

    if saw_revoked_match:
        raise ValidationError("catalog signature uses a key listed in revoked_key_hashes")
    raise ValidationError("catalog signature failed minisign verification")


def _load_pubkey_arg(spec: str) -> str:
    if os.path.isfile(spec):
        try:
            return _read_bytes(spec, MAX_SIG_BYTES, f'public key "{spec}"').decode("utf-8", errors="strict").strip()
        except UnicodeDecodeError as err:
            raise ValidationError(f'public key "{spec}": invalid UTF-8 ({err})') from err
    return spec.strip()


def good_store_id(value: Any) -> bool:
    return isinstance(value, str) and bool(RE_STORE_ID.fullmatch(value)) and ".." not in value


def good_plugin_id(value: Any) -> bool:
    return (
        isinstance(value, str)
        and bool(RE_PLUGIN_ID.fullmatch(value))
        and ".." not in value
        and value != "catalog"
    )


def check_plain_text(field: str, value: Any, max_chars: int, allow_empty: bool) -> str:
    if not isinstance(value, str):
        raise ValidationError(f"{field}: must be text")
    if not allow_empty and value.strip() == "":
        raise ValidationError(f"{field}: cannot be empty")
    if len(value) > max_chars:
        raise ValidationError(f"{field}: can be at most {max_chars} characters")
    for ch in value:
        code = ord(ch)
        if ch in ("<", ">") or ((code < 0x20 or code == 0x7F) and ch != "\n"):
            raise ValidationError(f"{field}: contains disallowed characters")
    return value


def parse_version_tuple(raw: str) -> tuple[list[int], str] | None:
    if not isinstance(raw, str) or not (1 <= len(raw) <= 32):
        return None
    without_build, _, build = raw.partition("+")
    if "+" in raw:
        if not build or not all(
            part and all(c.isascii() and (c.isalnum() or c == "-") for c in part)
            for part in build.split(".")
        ):
            return None
    core_str, has_dash, pre = without_build.partition("-")
    if has_dash:
        if not pre or not all(
            part and all(c.isascii() and (c.isalnum() or c == "-") for c in part)
            for part in pre.split(".")
        ):
            return None
    if not core_str:
        return None
    core_parts: list[int] = []
    for part in core_str.split("."):
        if not part or not all("0" <= c <= "9" for c in part):
            return None
        core_parts.append(int(part))
    return core_parts, pre


def check_version(field: str, value: Any) -> str:
    if not isinstance(value, str) or parse_version_tuple(value) is None:
        raise ValidationError(f'{field} "{value}": expected a readable version like 1.0.0')
    return value


def check_sha256(field: str, value: Any) -> str:
    if not isinstance(value, str) or not RE_SHA256.fullmatch(value):
        raise ValidationError(f"{field}: sha256 must be 64 lowercase hex characters")
    return value


def _is_private_or_loopback_host(host: str) -> bool:
    bare = host.lstrip("[").rstrip("]").rstrip(".").lower()
    if not bare:
        return True
    try:
        ip = ipaddress.ip_address(bare)
    except ValueError:
        return bare == "localhost" or bare.endswith(".localhost") or bare.endswith(".local")
    if isinstance(ip, ipaddress.IPv6Address):
        if ip.ipv4_mapped is not None:
            ip = ip.ipv4_mapped
        else:
            return ip.is_loopback or ip.is_unspecified or ip.is_private or ip.is_link_local or ip.is_multicast
    # IPv4 (including mapped) checks matching store_catalog.rs (`100.64.0.0/10` CGNAT included).
    octets = ip.packed
    is_cgnat = octets[0] == 100 and (64 <= octets[1] < 128)
    is_broadcast = str(ip) == "255.255.255.255"
    return (
        ip.is_loopback
        or ip.is_private
        or ip.is_link_local
        or ip.is_unspecified
        or is_broadcast
        or is_cgnat
    )


def check_creator_link(field: str, raw: Any) -> str:
    if not isinstance(raw, str):
        raise ValidationError(f"{field}: invalid link")
    if len(raw) > 240 or any(ord(c) < 0x20 or ord(c) == 0x7F or c.isspace() or c in "<>" for c in raw):
        raise ValidationError(f"{field}: invalid link")
    try:
        parsed = urllib.parse.urlsplit(raw)
    except ValueError as err:
        raise ValidationError(f"{field}: unreadable URL ({err})") from err
    if parsed.scheme.lower() != "https" or parsed.username is not None or parsed.password is not None:
        raise ValidationError(f"{field}: links must use https without credentials")
    if not parsed.hostname:
        raise ValidationError(f"{field}: missing host")
    if _is_private_or_loopback_host(parsed.hostname):
        raise ValidationError(f"{field}: private or loopback hosts aren't allowed")
    return raw


def is_relative_catalog_path(url: str) -> bool:
    if not url or url.startswith("/") or "\\" in url:
        return False
    segs = url.split("/")
    if any(seg in ("", ".", "..") for seg in segs):
        return False
    return all(c.isascii() and (c.isalnum() or c in "._-/") for c in url)


def check_file_url(field: str, url: Any) -> str:
    if not isinstance(url, str):
        raise ValidationError(f'{field} "": disallowed URL or path')
    if url.startswith("https://"):
        try:
            parsed = urllib.parse.urlsplit(url)
        except ValueError as err:
            raise ValidationError(f'{field} "{url}": unreadable URL ({err})') from err
        if (
            parsed.username is not None
            or parsed.password is not None
            or not parsed.hostname
            or parsed.hostname.lower() not in ALLOWED_REMOTE_URL_HOSTS
        ):
            raise ValidationError(f'{field} "{url}": disallowed URL host or credentials')
        return url
    if is_relative_catalog_path(url):
        return url
    raise ValidationError(f'{field} "{url}": disallowed URL or path')


def is_color(value: Any) -> bool:
    if not isinstance(value, str):
        return False
    if value == "transparent":
        return True
    if not value.startswith("#"):
        return False
    hx = value[1:]
    return len(hx) in (3, 4, 6, 8) and all(c in "0123456789abcdefABCDEF" for c in hx)


def sniff_asset_mime(data: bytes) -> str | None:
    if data.startswith(b"\x89PNG\r\n\x1a\n"):
        return "image/png"
    if data.startswith(b"\xff\xd8\xff"):
        return "image/jpeg"
    if data.startswith((b"GIF87a", b"GIF89a")):
        return "image/gif"
    if len(data) > 12 and data[0:4] == b"RIFF" and data[8:12] == b"WEBP":
        return "image/webp"
    if data.startswith(b"ID3") or (len(data) > 2 and data[0] == 0xFF and (data[1] & 0xE0) == 0xE0):
        return "audio/mpeg"
    if data.startswith(b"OggS"):
        return "audio/ogg"
    if len(data) > 12 and data[0:4] == b"RIFF" and data[8:12] == b"WAVE":
        return "audio/wav"
    return None


def sniff_design_media_mime(data: bytes) -> str | None:
    mime = sniff_asset_mime(data)
    if mime is not None:
        return mime
    if data.startswith(b"\x1a\x45\xdf\xa3"):
        return "video/webm"
    if len(data) >= 12 and data[4:8] == b"ftyp":
        return "video/mp4"
    return None


def asset_matches_mime(mime: str, data: bytes) -> bool:
    if mime == "image/png":
        return data.startswith(b"\x89PNG\r\n\x1a\n")
    if mime == "image/jpeg":
        return data.startswith(b"\xff\xd8\xff")
    if mime == "image/gif":
        return data.startswith((b"GIF87a", b"GIF89a"))
    if mime == "image/webp":
        return len(data) > 12 and data[0:4] == b"RIFF" and data[8:12] == b"WEBP"
    if mime == "audio/mpeg":
        return data.startswith(b"ID3") or (len(data) > 2 and data[0] == 0xFF and (data[1] & 0xE0) == 0xE0)
    if mime == "audio/ogg":
        return data.startswith(b"OggS")
    if mime == "audio/wav":
        return len(data) > 12 and data[0:4] == b"RIFF" and data[8:12] == b"WAVE"
    return False


_ASCII_LOWER = str.maketrans("ABCDEFGHIJKLMNOPQRSTUVWXYZ", "abcdefghijklmnopqrstuvwxyz")

_HTML5_C1_MAP = {
    0x00: "\ufffd",
    0x80: "\u20ac",
    0x82: "\u201a",
    0x83: "\u0192",
    0x84: "\u201e",
    0x85: "\u2026",
    0x86: "\u2020",
    0x87: "\u2021",
    0x88: "\u02c6",
    0x89: "\u2030",
    0x8A: "\u0160",
    0x8B: "\u2039",
    0x8C: "\u0152",
    0x8E: "\u017d",
    0x91: "\u2018",
    0x92: "\u2019",
    0x93: "\u201c",
    0x94: "\u201d",
    0x95: "\u2022",
    0x96: "\u2013",
    0x97: "\u2014",
    0x98: "\u02dc",
    0x99: "\u2122",
    0x9A: "\u0161",
    0x9B: "\u203a",
    0x9C: "\u0153",
    0x9E: "\u017e",
    0x9F: "\u0178",
}

_HTML5_ENTITIES = html.entities.html5

_CSS_PRESENTATION_ATTRS = {
    "mask",
    "mask-image",
    "filter",
    "clip-path",
    "fill",
    "stroke",
    "marker",
    "marker-start",
    "marker-mid",
    "marker-end",
    "cursor",
    "shape-outside",
    "offset-path",
}

_VOID_HTML_TAGS = {
    "area",
    "base",
    "br",
    "col",
    "command",
    "embed",
    "hr",
    "img",
    "input",
    "keygen",
    "link",
    "menuitem",
    "meta",
    "param",
    "source",
    "track",
    "wbr",
}

_CLOSES_OPEN_P = {
    "address",
    "article",
    "aside",
    "blockquote",
    "details",
    "dialog",
    "dd",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hgroup",
    "hr",
    "li",
    "main",
    "menu",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "table",
    "ul",
}


def _html5_numeric_char(cp: int) -> str:
    if cp in _HTML5_C1_MAP:
        return _HTML5_C1_MAP[cp]
    if 0xD800 <= cp <= 0xDFFF or cp > 0x10FFFF:
        return "\ufffd"
    return chr(cp)


def _decode_html_attr_entities(s: str) -> str:
    if "&" not in s:
        return s
    n = len(s)
    out: list[str] = []
    i = 0
    while i < n:
        if s[i] != "&":
            out.append(s[i])
            i += 1
            continue
        if i + 1 < n and s[i + 1] == "#":
            j = i + 2
            radix = 10
            if j < n and s[j] in ("x", "X"):
                radix = 16
                j += 1
            start = j
            cp = 0
            while j < n:
                ch = s[j]
                if radix == 16 and ch in "0123456789abcdefABCDEF":
                    cp = min(0x110000, cp * 16 + int(ch, 16))
                    j += 1
                elif radix == 10 and "0" <= ch <= "9":
                    cp = min(0x110000, cp * 10 + int(ch))
                    j += 1
                else:
                    break
            if j > start:
                if j < n and s[j] == ";":
                    j += 1
                out.append(_html5_numeric_char(cp))
                i = j
                continue
            out.append("&")
            i += 1
            continue
        max_len = 0
        while i + 1 + max_len < n and max_len < 32:
            ch = s[i + 1 + max_len]
            if ch.isascii() and ch.isalnum():
                max_len += 1
            else:
                if ch == ";":
                    max_len += 1
                break
        matched: tuple[int, str] | None = None
        for k in range(max_len, 0, -1):
            cand = s[i + 1 : i + 1 + k]
            val = _HTML5_ENTITIES.get(cand)
            if val is not None:
                matched = (k, val)
                break
        if matched is not None:
            k, val = matched
            ends_semi = s[i + k] == ";"
            nxt_idx = i + 1 + k
            blocked = (
                not ends_semi
                and nxt_idx < n
                and (s[nxt_idx] == "=" or (s[nxt_idx].isascii() and s[nxt_idx].isalnum()))
            )
            if not blocked:
                out.append(val)
                i = nxt_idx
                continue
        out.append("&")
        i += 1
    return "".join(out)


def _escape_html_attr(s: str) -> str:
    return (
        s.replace("&", "&amp;")
        .replace('"', "&quot;")
        .replace("<", "&lt;")
        .replace(">", "&gt;")
    )


def _is_html5_whitespace(ch: str) -> bool:
    return ch in ("\t", "\n", "\x0c", "\r", " ")


def _is_css_non_ascii_ident(ch: str) -> bool:
    cp = ord(ch)
    return (
        cp == 0x00B7
        or 0x00C0 <= cp <= 0x00D6
        or 0x00D8 <= cp <= 0x00F6
        or 0x00F8 <= cp <= 0x037D
        or 0x037F <= cp <= 0x1FFF
        or cp in (0x200C, 0x200D, 0x203F, 0x2040)
        or 0x2070 <= cp <= 0x218F
        or 0x2C00 <= cp <= 0x2FEF
        or 0x3001 <= cp <= 0xD7FF
        or 0xF900 <= cp <= 0xFDCF
        or 0xFDF0 <= cp <= 0xFFFD
        or cp >= 0x10000
    )


def _is_css_ident_char(ch: str) -> bool:
    return (ch.isascii() and (ch.isalnum() or ch in ("_", "-"))) or _is_css_non_ascii_ident(ch)


def _starts_valid_css_escape(src: str, i: int) -> bool:
    return i + 1 < len(src) and src[i] == "\\" and src[i + 1] != "\n"


def _decode_css_hex(hex_str: str) -> str:
    cp = int(hex_str, 16)
    return chr(cp) if 1 <= cp <= 0x10FFFF and not (0xD800 <= cp <= 0xDFFF) else "\ufffd"


def _read_css_escape_raw(src: str, i: int, raw_out: list[str]) -> tuple[str | None, int]:
    if not _starts_valid_css_escape(src, i):
        return None, i
    n = len(src)
    raw_out.append("\\")
    i += 1
    hx: list[str] = []
    while len(hx) < 6 and i < n and src[i] in "0123456789abcdefABCDEF":
        raw_out.append(src[i])
        hx.append(src[i])
        i += 1
    if not hx:
        ch = src[i]
        raw_out.append(ch)
        return ch, i + 1
    if i < n and src[i] in (" ", "\t", "\n"):
        raw_out.append(src[i])
        i += 1
    return _decode_css_hex("".join(hx)), i


def _consume_css_ident(src: str, i: int, raw_out: list[str]) -> tuple[str, int]:
    n = len(src)
    decoded: list[str] = []
    while i < n:
        esc, nxt = _read_css_escape_raw(src, i, raw_out)
        if esc is not None:
            decoded.append(esc.translate(_ASCII_LOWER))
            i = nxt
        elif _is_css_ident_char(src[i]):
            raw_out.append(src[i])
            decoded.append(src[i].translate(_ASCII_LOWER))
            i += 1
        else:
            break
    return "".join(decoded), i


def _is_css_token_left_boundary(ch: str) -> bool:
    return _is_css_ident_char(ch) or ("0" <= ch <= "9") or ch in ("%", ")", "#")


def _is_css_token_right_boundary(ch: str) -> bool:
    return _is_css_ident_char(ch) or ("0" <= ch <= "9") or ch in ("#", ".")


def _strip_css_comments(preprocessed: str) -> str:
    n = len(preprocessed)
    out: list[str] = []
    quote: str | None = None
    i = 0
    while i < n:
        ch = preprocessed[i]
        if quote is not None:
            out.append(ch)
            i += 1
            if ch == "\\":
                if i < n:
                    if preprocessed[i] in "0123456789abcdefABCDEF":
                        hex_len = 0
                        while hex_len < 6 and i < n and preprocessed[i] in "0123456789abcdefABCDEF":
                            out.append(preprocessed[i])
                            i += 1
                            hex_len += 1
                        if i < n and preprocessed[i] in (" ", "\t", "\n"):
                            out.append(preprocessed[i])
                            i += 1
                    else:
                        out.append(preprocessed[i])
                        i += 1
            elif ch == quote or ch == "\n":
                quote = None
            continue
        if ch in ('"', "'"):
            quote = ch
            out.append(ch)
            i += 1
        elif ch == "/" and i + 1 < n and preprocessed[i + 1] == "*":
            end = preprocessed.find("*/", i + 2)
            if end != -1:
                nxt = preprocessed[end + 2] if end + 2 < n else None
                if out and nxt is not None and _is_css_token_left_boundary(out[-1][-1]) and _is_css_token_right_boundary(nxt):
                    out.append(" ")
                i = end + 2
            else:
                out.append("/*")
                i += 2
        elif preprocessed[i : i + 4] == "<!--":
            out.append("<!--")
            i += 4
        elif ch in ("#", "@") or ("0" <= ch <= "9"):
            if "0" <= ch <= "9":
                while i < n and "0" <= preprocessed[i] <= "9":
                    out.append(preprocessed[i])
                    i += 1
                if i + 1 < n and preprocessed[i] == "." and "0" <= preprocessed[i + 1] <= "9":
                    out.append(".")
                    i += 1
                    while i < n and "0" <= preprocessed[i] <= "9":
                        out.append(preprocessed[i])
                        i += 1
            else:
                out.append(ch)
                i += 1
            _, i = _consume_css_ident(preprocessed, i, out)
        elif _is_css_ident_char(ch) or _starts_valid_css_escape(preprocessed, i):
            ident, i = _consume_css_ident(preprocessed, i, out)
            if ident == "url" and i < n and preprocessed[i] == "(":
                out.append("(")
                i += 1
                j = i
                while j < n and preprocessed[j] in (" ", "\t", "\n"):
                    j += 1
                if not (j < n and preprocessed[j] in ('"', "'")):
                    while i < n:
                        u = preprocessed[i]
                        out.append(u)
                        i += 1
                        if u == "\\":
                            if i < n and preprocessed[i] != "\n":
                                out.append(preprocessed[i])
                                i += 1
                        elif u == ")":
                            break
        else:
            out.append(ch)
            i += 1
    return "".join(out)


def _decode_css_escapes(text: str) -> str:
    n = len(text)
    out: list[str] = []
    i = 0
    while i < n:
        if text[i] != "\\":
            out.append(text[i])
            i += 1
            continue
        if i + 1 >= n:
            out.append("\\")
            i += 1
            continue
        if text[i + 1] == "\n":
            i += 2
            continue
        if text[i + 1] in "0123456789abcdefABCDEF":
            i += 1
            hx: list[str] = []
            while len(hx) < 6 and i < n and text[i] in "0123456789abcdefABCDEF":
                hx.append(text[i])
                i += 1
            if i < n and text[i] in (" ", "\t", "\n"):
                i += 1
            out.append(_decode_css_hex("".join(hx)))
        else:
            out.append(text[i + 1])
            i += 2
    return "".join(out)


def canonicalize_css(css: str) -> str:
    cur = css
    for _ in range(3):
        preprocessed = cur.replace("\r\n", "\n").replace("\r", "\n").replace("\x0c", "\n").replace("\x00", "\ufffd")
        no_comments = _strip_css_comments(preprocessed)
        nxt = _decode_css_escapes(no_comments)
        if nxt == cur:
            return nxt
        cur = nxt
    return cur


def check_css_canonical(path: str, css: str) -> str:
    if not isinstance(css, str):
        raise ValidationError(f"{path}: must be text")
    if len(css) > MAX_CSS:
        raise ValidationError(f"{path}: custom CSS can be up to {MAX_CSS} characters")
    canon = canonicalize_css(css)
    if "/*" in canon or "\\" in canon:
        raise ValidationError(
            f"{path}: Custom CSS can't contain comments (/* */) or backslashes. Remove them and try again."
        )
    lower = canon.translate(_ASCII_LOWER)
    if "@import" in lower:
        raise ValidationError(f"{path}: @import isn't allowed; paste the CSS itself")
    for bad in ("expression(", "javascript:", "-moz-binding", "behavior:", "image-set(", "src("):
        if bad in lower:
            raise ValidationError(f'{path}: "{bad}" isn\'t allowed in custom CSS')
    pos = 0
    while True:
        at = lower.find("url(", pos)
        if at == -1:
            break
        inner = lower[at + 4 :].lstrip(" \t\n\r\x0c").lstrip("\"'")
        if not inner.startswith("data:image/"):
            raise ValidationError(
                f"{path}: url() can only use data:image/... pictures; files from the internet aren't allowed"
            )
        pos = at + 4
    return canon


def check_css(path: str, css: str) -> None:
    check_css_canonical(path, css)


def tokens_in(text: str) -> list[str]:
    out: list[str] = []
    i = 0
    n = len(text)
    while i < n:
        if text[i] == "{":
            if i + 1 < n and text[i + 1] == "{":
                i += 2
                continue
            close = text.find("}", i + 1)
            if close == -1:
                break
            inner = text[i + 1 : close]
            raw = inner.split("|", 1)[0]
            if raw and all(c.isascii() and (c.isalnum() or c in "_:") for c in raw):
                out.append(raw)
            i = close + 1
            continue
        i += 1
    return out


def validate_template_tokens(var_name: str, src: str, custom_keys: set[str]) -> None:
    if not isinstance(src, str):
        raise ValidationError(f"variation '{var_name}': template must be text")
    if len(src) > MAX_TEMPLATE_CHARS:
        raise ValidationError(f"variation '{var_name}': template is longer than {MAX_TEMPLATE_CHARS} characters")
    i = 0
    n = len(src)
    while i < n:
        ch = src[i]
        if ch == "{":
            if i + 1 < n and src[i + 1] == "{":
                i += 2
                continue
            close = src.find("}", i + 1)
            if close == -1:
                raise ValidationError(f"variation '{var_name}': '{{' at character {i} is never closed")
            inner = src[i + 1 : close]
            parts = inner.split("|")
            name = parts[0].strip()
            plain = lambda s: all(c.isascii() and (c.isalnum() or c in "_.") for c in s)
            named_counter = name.startswith("count:") and len(name) > 6
            if not name or not (plain(name) or (named_counter and plain(name[6:]))):
                raise ValidationError(f"variation '{var_name}': '{{{inner}}}' isn't a valid variable name")
            for raw_filter in parts[1:]:
                rf = raw_filter.strip()
                fname, has_col, arg = rf.partition(":")
                fname = fname.strip()
                if not has_col:
                    if fname not in ("upper", "lower", "title"):
                        raise ValidationError(f"variation '{var_name}': unknown template filter '{rf}'")
                elif fname == "truncate":
                    if not arg.strip().isdigit():
                        raise ValidationError(f"variation '{var_name}': bad template filter '{rf}'")
                elif fname == "default":
                    pass
                else:
                    raise ValidationError(f"variation '{var_name}': unknown template filter '{rf}'")
            if name not in KNOWN_VARS and name not in custom_keys:
                raise ValidationError(f"variation '{var_name}': unknown template token '{{{name}}}'")
            i = close + 1
        elif ch == "}":
            if i + 1 < n and src[i + 1] == "}":
                i += 2
                continue
            raise ValidationError(f"variation '{var_name}': unmatched '}}' at character {i}")
        else:
            i += 1


def _is_valid_field_key(key: str, extra_builtin_vars: tuple[str, ...] = ()) -> bool:
    if not isinstance(key, str) or not (1 <= len(key) <= MAX_FIELD_KEY_LEN):
        return False
    if not RE_FIELD_KEY.fullmatch(key):
        return False
    return (
        key not in ("__proto__", "constructor", "prototype")
        and key not in KNOWN_VARS
        and key not in extra_builtin_vars
    )


def _validate_field_value(var_name: str, field_def: dict[str, Any], value: Any) -> None:
    key = field_def["key"]
    kind = field_def.get("type")
    if kind == "text":
        if not isinstance(value, str):
            raise ValidationError(f"variation '{var_name}': field '{key}': expected text")
        if len(value) > MAX_FIELD_TEXT_LEN:
            raise ValidationError(f"variation '{var_name}': field '{key}': text can be up to {MAX_FIELD_TEXT_LEN} chars")
    elif kind == "number":
        if not _is_num(value):
            raise ValidationError(f"variation '{var_name}': field '{key}': expected finite number")
        fmin = field_def.get("min")
        fmax = field_def.get("max")
        if fmin is not None and float(value) < float(fmin):
            raise ValidationError(f"variation '{var_name}': field '{key}': value must be at least {fmin}")
        if fmax is not None and float(value) > float(fmax):
            raise ValidationError(f"variation '{var_name}': field '{key}': value must be at most {fmax}")
    elif kind == "color":
        if not is_color(value):
            raise ValidationError(f"variation '{var_name}': field '{key}': use #rrggbb or transparent")
    elif kind == "toggle":
        if not isinstance(value, bool):
            raise ValidationError(f"variation '{var_name}': field '{key}': expected true or false")
    elif kind == "select":
        options = field_def.get("options") or []
        if not isinstance(value, str) or value not in options:
            raise ValidationError(f"variation '{var_name}': field '{key}': value isn't one of its options")
    else:
        raise ValidationError(f"variation '{var_name}': field '{key}': unsupported type '{kind}'")


def validate_custom_fields(
    var_name: str,
    fields: Any,
    values: Any,
    extra_builtin_vars: tuple[str, ...] = (),
) -> set[str]:
    if not isinstance(fields, list):
        raise ValidationError(f"variation '{var_name}': fields must be a list")
    if not isinstance(values, dict):
        raise ValidationError(f"variation '{var_name}': field_values must be an object")
    if len(fields) > MAX_CUSTOM_FIELDS:
        raise ValidationError(f"variation '{var_name}': can have at most {MAX_CUSTOM_FIELDS} custom fields")
    keys: set[str] = set()
    by_key: dict[str, dict[str, Any]] = {}
    for f in fields:
        if not isinstance(f, dict):
            raise ValidationError(f"variation '{var_name}': each custom field must be an object")
        key = f.get("key")
        if not _is_valid_field_key(key, extra_builtin_vars):
            raise ValidationError(f"variation '{var_name}': invalid custom field key '{key}'")
        if key in keys:
            raise ValidationError(f"variation '{var_name}': duplicate custom field key '{key}'")
        keys.add(key)
        label = f.get("label")
        if not isinstance(label, str) or not (1 <= len(label.strip()) <= MAX_FIELD_LABEL_LEN):
            raise ValidationError(f"variation '{var_name}': field '{key}': label must be 1 to {MAX_FIELD_LABEL_LEN} chars")
        fkind = f.get("type")
        if fkind == "number":
            fmin, fmax = f.get("min"), f.get("max")
            if (fmin is not None and not _is_num(fmin)) or (fmax is not None and not _is_num(fmax)):
                raise ValidationError(f"variation '{var_name}': field '{key}': min and max must be finite numbers")
            if fmin is not None and fmax is not None and float(fmin) > float(fmax):
                raise ValidationError(f"variation '{var_name}': field '{key}': min cannot exceed max")
        elif fkind == "select":
            opts = f.get("options")
            if not isinstance(opts, list) or not (1 <= len(opts) <= MAX_SELECT_OPTIONS):
                raise ValidationError(
                    f"variation '{var_name}': field '{key}': select needs 1 to {MAX_SELECT_OPTIONS} options"
                )
            seen_opts: set[str] = set()
            for opt in opts:
                if not isinstance(opt, str) or not (1 <= len(opt.strip()) <= MAX_FIELD_LABEL_LEN) or opt in seen_opts:
                    raise ValidationError(
                        f"variation '{var_name}': field '{key}': select options must be unique and 1 to {MAX_FIELD_LABEL_LEN} chars"
                    )
                seen_opts.add(opt)
        _validate_field_value(var_name, f, f.get("default"))
        by_key[key] = f

    for k, v in values.items():
        if k not in by_key:
            raise ValidationError(f"variation '{var_name}': unknown custom field value '{k}'")
        _validate_field_value(var_name, by_key[k], v)
    return keys


def _url_attr_ok(value: str) -> bool:
    v = value.strip().lower()
    if any(ord(c) < 0x20 or ord(c) == 0x7F or c.isspace() for c in v) or "\\" in v:
        return False
    if v.startswith("#"):
        return True
    if "&" in v and not v.startswith("https://"):
        return False
    if v.startswith("data:image/"):
        rest = v[len("data:image/") :]
        return any(rest.startswith(f"{t};") for t in ("png", "jpeg", "gif", "webp", "avif"))
    if v.startswith("https://"):
        rest = v[len("https://") :]
        host = rest.split("/", 1)[0].split("?", 1)[0].split("#", 1)[0]
        return host in ALLOWED_HTML_ASSET_HOSTS
    return False


def _token_attr_ok(name: str) -> bool:
    return name in ("alt", "title", "aria-label", "aria-description", "aria-valuetext") or name.startswith("data-")


def _contains_html_char_ref(s: str) -> bool:
    n = len(s)
    for i in range(n - 1):
        if s[i] == "&" and (s[i + 1] == "#" or (s[i + 1].isascii() and s[i + 1].isalpha())):
            return True
    return False


def _has_encoded_brace(s: str) -> bool:
    i = 0
    n = len(s)
    while i < n:
        if s[i] != "&":
            i += 1
            continue
        if i + 1 < n and s[i + 1] == "#":
            j = i + 2
            radix = 10
            if j < n and s[j] in ("x", "X"):
                radix = 16
                j += 1
            start = j
            val = 0
            while j < n:
                ch = s[j]
                if radix == 16 and ch in "0123456789abcdefABCDEF":
                    val = min(0x10FFFF, val * 16 + int(ch, 16))
                    j += 1
                elif radix == 10 and "0" <= ch <= "9":
                    val = min(0x10FFFF, val * 10 + int(ch))
                    j += 1
                else:
                    break
            if j > start and val in (123, 125):
                return True
            i += 1
            continue
        rest = s[i + 1 : i + 8].lower()
        if any(rest.startswith(name) for name in ("lbrace;", "rbrace;", "lcub;", "rcub;")):
            return True
        i += 1
    return False


def _is_fragment_url_only(value: str) -> bool:
    trimmed = value.strip(" \t\n\x0c\r")
    lower = trimmed.translate(_ASCII_LOWER)
    if not lower.startswith("url(") or not trimmed.endswith(")"):
        return False
    inner = trimmed[4:-1].strip(" \t\n\x0c\r")
    if not inner.startswith("#"):
        return False
    ident = inner[1:]
    return bool(ident) and all(c.isascii() and (c.isalnum() or c in ("_", "-")) for c in ident)


def _check_presentation_attr_css(var_name: str, aname: str, decoded: str) -> str:
    canon = canonicalize_css(decoded)
    if "/*" in canon or "\\" in canon:
        raise ValidationError(f'variation \'{var_name}\': custom HTML "{aname}" can\'t contain comments or backslashes')
    lower = canon.translate(_ASCII_LOWER)
    for bad in ("@import", "expression(", "javascript:", "-moz-binding", "behavior:", "image-set(", "src("):
        if bad in lower:
            raise ValidationError(f'variation \'{var_name}\': custom HTML "{bad}" isn\'t allowed in "{aname}"')
    if ("url(" in lower or "url(" in decoded.translate(_ASCII_LOWER)) and not _is_fragment_url_only(canon):
        raise ValidationError(f'variation \'{var_name}\': custom HTML "{aname}" can only use url(#id) references')
    return canon


def canonicalize_custom_html(
    var_name: str,
    html_src: str,
    custom_keys: set[str],
    extra_builtin_vars: tuple[str, ...] = (),
) -> str:
    if not isinstance(html_src, str):
        raise ValidationError(f"variation '{var_name}': custom HTML must be text")
    if "<!--" in html_src:
        raise ValidationError(f"variation '{var_name}': custom HTML can't use HTML comments (<!--)")
    lower = html_src.translate(_ASCII_LOWER)
    n = len(html_src)
    i = 0
    text_buf: list[str] = []
    out: list[str] = []
    open_stack: list[str] = []

    def flush_text() -> None:
        if not text_buf:
            return
        chunk = "".join(text_buf)
        text_buf.clear()
        if _has_encoded_brace(chunk):
            raise ValidationError(f"variation '{var_name}': custom HTML can't use HTML character references for '{{' or '}}'")
        for tok in tokens_in(chunk):
            if tok not in KNOWN_VARS and tok not in extra_builtin_vars and tok not in custom_keys:
                raise ValidationError(f"variation '{var_name}': unknown template token '{{{tok}}}'")
        out.append(chunk)

    while i < n:
        if html_src[i] != "<":
            text_buf.append(html_src[i])
            i += 1
            continue
        rest = lower[i : min(n, i + 9)]
        if rest.startswith("<!") or rest.startswith("<?"):
            raise ValidationError(
                f"variation '{var_name}': custom HTML can't use <! or <? markup in custom HTML"
            )
        nxt = html_src[i + 1] if i + 1 < n else " "
        if not (nxt.isascii() and nxt.isalpha()) and not (
            nxt == "/" and i + 2 < n and html_src[i + 2].isascii() and html_src[i + 2].isalpha()
        ):
            text_buf.append("<")
            i += 1
            continue
        flush_text()
        tag_open_idx = i
        closing = nxt == "/"
        i += 2 if closing else 1
        start = i
        while i < n and not (_is_html5_whitespace(html_src[i]) or html_src[i] in ("/", ">")):
            i += 1
        tag = lower[start:i]
        attrs_start = i
        if "{" in tag:
            raise ValidationError(f"variation '{var_name}': custom HTML can't put a {{token}} in a tag name")
        if tag in BANNED_HTML_TAGS:
            raise ValidationError(
                f"variation '{var_name}': custom HTML can't use <{tag}>: custom alerts are HTML and CSS only"
            )
        attrs: list[tuple[str, str, str, str, bool, str | None]] = []
        while True:
            ws_start = i
            while i < n and (_is_html5_whitespace(html_src[i]) or html_src[i] == "/"):
                i += 1
            if i >= n:
                raise ValidationError(f"variation '{var_name}': custom HTML has a tag that never closes")
            if html_src[i] == ">":
                tail_ws = html_src[ws_start:i]
                i += 1
                break
            ws_before = html_src[ws_start:i]
            astart = i
            while i < n and not (_is_html5_whitespace(html_src[i]) or html_src[i] in ("=", ">", "/")):
                i += 1
            aname = lower[astart:i]
            if not aname or "{" in aname:
                raise ValidationError(
                    f"variation '{var_name}': custom HTML can't put a {{token}} where an attribute name goes"
                )
            while i < n and _is_html5_whitespace(html_src[i]):
                i += 1
            val = ""
            had_equals = False
            raw_quote: str | None = None
            if i < n and html_src[i] == "=":
                had_equals = True
                i += 1
                while i < n and _is_html5_whitespace(html_src[i]):
                    i += 1
                if i < n and html_src[i] in ('"', "'"):
                    q = html_src[i]
                    raw_quote = q
                    i += 1
                    vstart = i
                    while i < n and html_src[i] != q:
                        i += 1
                    if i >= n:
                        raise ValidationError(
                            f"variation '{var_name}': custom HTML has an attribute that never closes"
                        )
                    val = html_src[vstart:i]
                    i += 1
                else:
                    vstart = i
                    while i < n and not _is_html5_whitespace(html_src[i]) and html_src[i] != ">":
                        i += 1
                    val = html_src[vstart:i]
            attrs.append((ws_before, html_src[astart:i], aname, val, had_equals, raw_quote))
        if closing:
            for pos in range(len(open_stack) - 1, -1, -1):
                if open_stack[pos] == tag:
                    del open_stack[pos:]
                    break
            out.append(html_src[tag_open_idx:i])
            continue
        in_svg = "svg" in open_stack
        self_closing = tail_ws.endswith("/")
        if tag == "style" and open_stack:
            raise ValidationError(
                f"variation '{var_name}': custom HTML can't put <style> inside another element; keep <style> at the top level"
            )
        rendered_tag: list[str] = [html_src[tag_open_idx:attrs_start]]
        for ws_before, raw_slice, aname, val, had_equals, raw_quote in attrs:
            rewritten: str | None = None
            if aname.startswith("on") or aname in ("srcdoc", "formaction", "action", "http-equiv", "ping", "srcset"):
                raise ValidationError(f'variation \'{var_name}\': custom HTML can\'t use "{aname}" attribute')
            if aname in URL_ATTRS:
                decoded = _decode_html_attr_entities(val)
                if tokens_in(val) or tokens_in(decoded) or _has_encoded_brace(val):
                    raise ValidationError(f'variation \'{var_name}\': custom HTML can\'t put {{token}} in "{aname}"')
                if (
                    not _url_attr_ok(val)
                    or not _url_attr_ok(decoded)
                    or ("url(" in decoded.translate(_ASCII_LOWER) and not _is_fragment_url_only(decoded))
                ):
                    raise ValidationError(
                        f'variation \'{var_name}\': custom HTML "{aname}" can only use #anchor, data:image/, or an allowed picture host'
                    )
            elif aname == "style":
                decoded = _decode_html_attr_entities(val)
                if _has_encoded_brace(val) or tokens_in(val) or tokens_in(decoded):
                    raise ValidationError(f"variation '{var_name}': custom HTML can't put {{token}} in style attribute")
                canon = check_css_canonical(f"variation '{var_name}' style attribute", decoded)
                if had_equals and (canon != val or raw_quote is None or "&" in val):
                    rewritten = canon
            elif aname in _CSS_PRESENTATION_ATTRS:
                decoded = _decode_html_attr_entities(val)
                if _has_encoded_brace(val) or tokens_in(val) or tokens_in(decoded):
                    raise ValidationError(
                        f'variation \'{var_name}\': custom HTML cannot put {{token}} in attribute "{aname}"'
                    )
                canon = _check_presentation_attr_css(var_name, aname, decoded)
                if had_equals and (canon != val or raw_quote is None or "&" in val):
                    rewritten = canon
            else:
                decoded = _decode_html_attr_entities(val)
                if "url(" in decoded.translate(_ASCII_LOWER) and not _is_fragment_url_only(decoded):
                    raise ValidationError(
                        f'variation \'{var_name}\': custom HTML "{aname}" can only use url(#id) references'
                    )
                if _has_encoded_brace(val):
                    raise ValidationError(
                        f"variation '{var_name}': custom HTML can't use HTML character references for '{{' or '}}'"
                    )
                for tok in [*tokens_in(val), *tokens_in(decoded)]:
                    if not _token_attr_ok(aname):
                        raise ValidationError(
                            f'variation \'{var_name}\': custom HTML cannot put {{{tok}}} in attribute "{aname}"'
                        )
                    if tok not in KNOWN_VARS and tok not in extra_builtin_vars and tok not in custom_keys:
                        raise ValidationError(f"variation '{var_name}': unknown template token '{{{tok}}}'")
            rendered_tag.append(ws_before)
            if rewritten is not None:
                rendered_tag.append(f'{aname}="{_escape_html_attr(rewritten)}"')
            else:
                rendered_tag.append(raw_slice)
        rendered_tag.append(tail_ws)
        rendered_tag.append(">")
        out.append("".join(rendered_tag))
        if tag == "style":
            search_from = i
            end = n
            while True:
                cand = lower.find("</style", search_from)
                if cand == -1:
                    break
                if cand + 7 >= n or _is_html5_whitespace(html_src[cand + 7]) or html_src[cand + 7] in ("/", ">"):
                    end = cand
                    break
                search_from = cand + 7
            css_block = html_src[i:end]
            if "<" in css_block:
                raise ValidationError(f"variation '{var_name}': custom HTML can't put < inside <style>")
            if _contains_html_char_ref(css_block):
                raise ValidationError(
                    f"variation '{var_name}': custom HTML can't use HTML character references inside <style>"
                )
            canon_block = check_css_canonical(f"variation '{var_name}' <style>", css_block)
            if "<" in canon_block:
                raise ValidationError(f"variation '{var_name}': custom HTML can't put < inside <style>")
            out.append(canon_block)
            i = end
        elif tag not in _VOID_HTML_TAGS and not (self_closing and (tag == "svg" or in_svg)):
            if open_stack and open_stack[-1] == "p" and tag in _CLOSES_OPEN_P:
                open_stack.pop()
            elif open_stack and open_stack[-1] == tag and tag in ("li", "dt", "dd"):
                open_stack.pop()
            open_stack.append(tag)
    flush_text()
    result = "".join(out)
    if len(result.encode("utf-8")) > MAX_CUSTOM_HTML_BYTES or len(result) > MAX_CUSTOM_HTML:
        raise ValidationError(f"variation '{var_name}': custom HTML exceeds {MAX_CUSTOM_HTML} chars")
    return result


def check_custom_html(
    var_name: str,
    html_src: str,
    custom_keys: set[str],
    extra_builtin_vars: tuple[str, ...] = (),
) -> None:
    canonicalize_custom_html(var_name, html_src, custom_keys, extra_builtin_vars)


def validate_variation(v: dict[str, Any]) -> None:
    if not isinstance(v, dict):
        raise ValidationError("variation must be an object")
    name = str(v.get("name") or "Default")
    vol = v.get("volume", 70)
    if not _is_int(vol) or not (0 <= vol <= 100):
        raise ValidationError(f"variation '{name}': volume must be 0 to 100")
    dur = v.get("duration_ms", 7_000)
    if not _is_int(dur) or not (MIN_DURATION_MS <= dur <= MAX_DURATION_MS):
        raise ValidationError(f"variation '{name}': duration_ms must be {MIN_DURATION_MS} to {MAX_DURATION_MS}")
    weight = v.get("weight", 1)
    if not _is_int(weight) or not (0 <= weight <= MAX_WEIGHT):
        raise ValidationError(f"variation '{name}': weight must be 0 to {MAX_WEIGHT}")
    anim = v.get("anim") or {"in_ms": 400, "out_ms": 350, "text_delay_ms": 150}
    if not isinstance(anim, dict):
        raise ValidationError(f"variation '{name}': anim must be an object")
    in_ms = anim.get("in_ms", 400)
    out_ms = anim.get("out_ms", 350)
    text_delay_ms = anim.get("text_delay_ms", 150)
    if not _is_int(in_ms) or not (0 <= in_ms <= MAX_IN_MS):
        raise ValidationError(f"variation '{name}': entrance timing must be 0 to {MAX_IN_MS} ms")
    if not _is_int(out_ms) or not (0 <= out_ms <= MAX_OUT_MS):
        raise ValidationError(f"variation '{name}': exit timing must be 0 to {MAX_OUT_MS} ms")
    if not _is_int(text_delay_ms) or not (0 <= text_delay_ms <= MAX_TEXT_DELAY_MS):
        raise ValidationError(f"variation '{name}': text delay must be 0 to {MAX_TEXT_DELAY_MS} ms")
    if in_ms + out_ms >= dur:
        raise ValidationError(f"variation '{name}': entrance plus exit must be shorter than duration")
    if text_delay_ms >= dur:
        raise ValidationError(f"variation '{name}': text delay must start before the alert ends")

    html_src = v.get("html", "")
    if not isinstance(html_src, str):
        raise ValidationError(f"variation '{name}': html must be text")
    if len(html_src.encode("utf-8")) > MAX_CUSTOM_HTML_BYTES or len(html_src) > MAX_CUSTOM_HTML:
        raise ValidationError(f"variation '{name}': custom HTML exceeds {MAX_CUSTOM_HTML} chars")
    css = v.get("css", "")
    canon_css = check_css_canonical(f"variation '{name}'.css", css)
    if "css" in v or canon_css:
        v["css"] = canon_css
    custom_keys = validate_custom_fields(name, v.get("fields", []), v.get("field_values", {}))
    for field_name in ("title", "body"):
        if field_name not in v or not isinstance(v[field_name], str):
            raise ValidationError(f"variation '{name}': missing text field '{field_name}'")
        validate_template_tokens(name, v[field_name], custom_keys)
    canon_html = canonicalize_custom_html(name, html_src, custom_keys)
    if "html" in v or canon_html:
        v["html"] = canon_html


def inspect_alert_bundle(data: bytes) -> dict[str, Any]:
    if not (1 <= len(data) <= MAX_ALERT_PACKAGE_BYTES):
        raise ValidationError(
            f"alert package is {len(data)} bytes; must be 1 to {MAX_ALERT_PACKAGE_BYTES} bytes"
        )
    try:
        bundle = loads_strict(data)
    except (UnicodeDecodeError, json.JSONDecodeError) as err:
        raise ValidationError(f"alert package isn't readable UTF-8 JSON: {err}") from err
    if not isinstance(bundle, dict):
        raise ValidationError("alert bundle must be a JSON object")
    if bundle.get("schema") != 1:
        raise ValidationError(f"alert bundle schema {bundle.get('schema')} isn't supported")
    if not good_store_id(bundle.get("id")):
        raise ValidationError(f'alert bundle id "{bundle.get("id")}": invalid store id')
    check_plain_text("alert bundle name", bundle.get("name"), 60, False)
    events = bundle.get("events")
    variations = bundle.get("variations")
    if not isinstance(events, list) or not events:
        raise ValidationError("alert bundle needs at least one event")
    for ev in events:
        if not isinstance(ev, str) or ev not in EVENT_KEYS:
            raise ValidationError(f'alert bundle event "{ev}": unsupported event key')
    if not isinstance(variations, list) or not (1 <= len(variations) <= MAX_ALERT_VARIATIONS):
        raise ValidationError(f"alert bundle needs 1 to {MAX_ALERT_VARIATIONS} variations")
    for var in variations:
        validate_variation(var)
    return bundle


def _design_has_brand_layer(design: dict[str, Any]) -> bool:
    kind = design.get("kind")
    content = design.get("content")
    if not isinstance(content, dict):
        return False
    scenes: list[Any] = []
    if kind == "theme" and isinstance(content.get("scenes"), list):
        scenes = content["scenes"]
    elif kind == "scene":
        scenes = [content]
    for sc in scenes:
        if not isinstance(sc, dict):
            continue
        for layer in sc.get("layers") or []:
            if not isinstance(layer, dict):
                continue
            if layer.get("kind") == "brand":
                return True
            if layer.get("kind") == "layer" and isinstance(layer.get("config"), dict):
                if layer["config"].get("type") == "brand":
                    return True
    return False


def _validate_alert_design_media(content: dict[str, Any], prefix: str) -> None:
    groups: list[tuple[str, Any]] = []
    events = content.get("events")
    if isinstance(events, dict):
        for ek, grp in events.items():
            groups.append((f"{prefix}.content.events.{ek}", grp))
    plat_events = content.get("platform_events")
    if isinstance(plat_events, dict):
        for plat, pmap in plat_events.items():
            if isinstance(pmap, dict):
                for ek, grp in pmap.items():
                    groups.append((f"{prefix}.content.platform_events.{plat}.{ek}", grp))
    for gpath, grp in groups:
        if not isinstance(grp, dict):
            continue
        variations = grp.get("variations")
        if not isinstance(variations, list):
            continue
        for idx, var in enumerate(variations):
            if not isinstance(var, dict):
                continue
            look = var.get("look")
            if not isinstance(look, dict):
                continue
            media = look.get("media")
            if not isinstance(media, dict):
                continue
            mpath = f"{gpath}.variations[{idx}].look.media"
            mkind = media.get("kind")
            if mkind not in MEDIA_KINDS:
                raise ValidationError(f"{mpath}.kind: unsupported media kind '{mkind}'")
            graphic = media.get("graphic")
            if mkind == "graphic":
                if not isinstance(graphic, str) or graphic not in GRAPHIC_IDS:
                    raise ValidationError(
                        f"{mpath}.graphic: '{graphic}' is not a supported character ({', '.join(GRAPHIC_IDS)})"
                    )
            elif graphic is not None:
                raise ValidationError(f"{mpath}.graphic: only media.kind 'graphic' can set a character")


def validate_design_object(
    design: Any,
    prefix: str = "design",
    *,
    allow_builtin: bool = False,
) -> dict[str, Any]:
    if not isinstance(design, dict):
        raise ValidationError(f"{prefix}: must be a JSON object")
    schema = design.get("schema")
    if not _is_int(schema) or not (1 <= schema <= MAX_DESIGN_SCHEMA):
        raise ValidationError(f"{prefix}.schema: must be 1..={MAX_DESIGN_SCHEMA} (got {schema!r})")
    did = design.get("id")
    if not isinstance(did, str) or not did or len(did) > 80 or not all(
        c.isascii() and (c.isalnum() or c in "._-") for c in did
    ):
        raise ValidationError(f"{prefix}.id: invalid slug")
    name = design.get("name")
    if not isinstance(name, str) or not (1 <= len(name.strip()) <= 60):
        raise ValidationError(f"{prefix}.name: must be 1 to 60 characters")
    desc = design.get("description", "")
    if not isinstance(desc, str) or len(desc) > 200:
        raise ValidationError(f"{prefix}.description: can be up to 200 characters")
    origin = design.get("origin")
    if isinstance(origin, dict):
        if origin.get("from") is not None:
            if not isinstance(origin["from"], str) or len(origin["from"]) > 120:
                raise ValidationError(f"{prefix}.origin.from: can be up to 120 characters")
        if origin.get("source") is not None:
            src = origin["source"]
            if not isinstance(src, str) or not src or len(src) > 80:
                raise ValidationError(f"{prefix}.origin.source: invalid slug")

    is_built_in = design.get("built_in", False)
    is_branded = design.get("branded", False)
    if not isinstance(is_built_in, bool) or not isinstance(is_branded, bool):
        raise ValidationError(f"{prefix}: built_in and branded must be booleans")
    if not allow_builtin:
        if is_built_in or is_branded:
            raise ValidationError(f"{prefix}: store items cannot set built_in or branded")
    else:
        if not is_built_in:
            raise ValidationError(f"{prefix}: core items must set built_in=true")
        if not is_branded and _design_has_brand_layer(design):
            raise ValidationError(f"{prefix}: Ferrocast brand layer requires branded=true")

    tags = design.get("tags")
    if not isinstance(tags, dict):
        raise ValidationError(f"{prefix}.tags: must be an object")
    if tags.get("style") not in STYLE_TAGS or tags.get("motion") not in MOTION_TAGS:
        raise ValidationError(f"{prefix}.tags: invalid style or motion tag")
    kind = design.get("kind")
    if kind not in ("alert", "theme", "scene", "widget"):
        raise ValidationError(f"{prefix}.kind: invalid kind '{kind}'")
    content = design.get("content")
    if not isinstance(content, dict):
        raise ValidationError(f"{prefix}.content: must be an object")
    if kind == "alert":
        _validate_alert_design_media(content, prefix)
    elif kind == "widget":
        _validate_widget_config_custom(content.get("widget"), content.get("config"), f"{prefix}.content.config")
    elif kind == "scene":
        _validate_scene_custom_widgets(content, f"{prefix}.content")
    elif kind == "theme":
        scenes = content.get("scenes")
        if isinstance(scenes, list):
            for idx, sc in enumerate(scenes):
                if isinstance(sc, dict):
                    _validate_scene_custom_widgets(sc, f"{prefix}.content.scenes[{idx}]")
    # Walk layers recursively for custom CSS / brand mark / URL hygiene.
    _check_design_content_safety(content, prefix, allow_brand_layer=allow_builtin)
    return design


def _validate_widget_config_custom(widget_kind: Any, config: Any, path: str) -> None:
    if not isinstance(config, dict):
        return
    custom = config.get("custom")
    if custom is None:
        return
    if not isinstance(custom, dict):
        raise ValidationError(f"{path}.custom: must be an object")
    enabled = custom.get("enabled", False)
    if not isinstance(enabled, bool):
        raise ValidationError(f"{path}.custom.enabled: must be true or false")
    html_src = custom.get("html", "")
    if not isinstance(html_src, str):
        raise ValidationError(f"{path}.custom.html: must be text")
    if len(html_src.encode("utf-8")) > MAX_CUSTOM_HTML_BYTES or len(html_src) > MAX_CUSTOM_HTML:
        raise ValidationError(f"{path}.custom.html: custom HTML exceeds {MAX_CUSTOM_HTML} chars")
    css = custom.get("css", "")
    canon_css = check_css_canonical(f"{path}.custom.css", css)
    if "css" in custom or canon_css:
        custom["css"] = canon_css
    extra_vars = WIDGET_BUILTIN_VARS.get(widget_kind, ()) if isinstance(widget_kind, str) else ()
    custom_keys = validate_custom_fields(
        path,
        custom.get("fields", []),
        custom.get("field_values", {}),
        extra_builtin_vars=extra_vars,
    )
    canon_html = canonicalize_custom_html(path, html_src, custom_keys, extra_builtin_vars=extra_vars)
    if "html" in custom or canon_html:
        custom["html"] = canon_html


def _validate_scene_custom_widgets(scene: dict[str, Any], path: str) -> None:
    layers = scene.get("layers")
    if not isinstance(layers, list):
        return
    for idx, layer in enumerate(layers):
        if isinstance(layer, dict):
            _validate_widget_config_custom(
                layer.get("kind"),
                layer.get("config"),
                f"{path}.layers[{idx}].config",
            )


def _check_design_content_safety(obj: Any, path: str, *, allow_brand_layer: bool = False) -> None:
    if isinstance(obj, list):
        for idx, item in enumerate(obj):
            _check_design_content_safety(item, f"{path}[{idx}]", allow_brand_layer=allow_brand_layer)
        return
    if not isinstance(obj, dict):
        return
    if not allow_brand_layer:
        if obj.get("kind") == "brand":
            raise ValidationError(f"{path}: Ferrocast brand layer is forbidden in shared store designs")
        if obj.get("kind") == "layer" and isinstance(obj.get("config"), dict) and obj["config"].get("type") == "brand":
            raise ValidationError(f"{path}: Ferrocast brand layer is forbidden in shared store designs")
    css = obj.get("css")
    if isinstance(css, str) and css:
        obj["css"] = check_css_canonical(f"{path}.css", css)
    for key, val in obj.items():
        if key == "type" and val == "iframe":
            raise ValidationError(f"{path}.type: iframe layers are not allowed")
        if isinstance(val, (dict, list)):
            _check_design_content_safety(val, f"{path}.{key}", allow_brand_layer=allow_brand_layer)


def inspect_design_archive(path_or_bytes: str | bytes) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    if isinstance(path_or_bytes, str):
        size = os.path.getsize(path_or_bytes)
        if not (1 <= size <= MAX_DESIGN_PACKAGE_BYTES):
            raise ValidationError(
                f"design package is {size} bytes; must be 1 to {MAX_DESIGN_PACKAGE_BYTES} bytes"
            )
        z_target: Any = path_or_bytes
    else:
        if not (1 <= len(path_or_bytes) <= MAX_DESIGN_PACKAGE_BYTES):
            raise ValidationError(
                f"design package is {len(path_or_bytes)} bytes; must be 1 to {MAX_DESIGN_PACKAGE_BYTES} bytes"
            )
        z_target = io.BytesIO(path_or_bytes)

    try:
        with zipfile.ZipFile(z_target, "r") as zf:
            infos = zf.infolist()
            if len(infos) > MAX_DESIGN_ENTRIES:
                raise ValidationError(f".ferrodesign has {len(infos)} entries; max is {MAX_DESIGN_ENTRIES}")
            total_unpacked = sum(info.file_size for info in infos)
            if total_unpacked > MAX_DESIGN_UNPACKED_BYTES:
                raise ValidationError(
                    f".ferrodesign unpacks to {total_unpacked} bytes; max is {MAX_DESIGN_UNPACKED_BYTES}"
                )

            manifest: dict[str, Any] | None = None
            designs: list[tuple[str, dict[str, Any]]] = []
            media_hashes: dict[str, tuple[str, bytes]] = {}
            seen_design_ids: set[str] = set()

            for info in infos:
                name = info.filename
                if info.is_dir():
                    continue
                if name.startswith("/") or "\\" in name or ".." in name.split("/"):
                    raise ValidationError(f".ferrodesign contains unsafe entry path '{name}'")
                ext = name.rsplit(".", 1)[-1].lower() if "." in posixpath.basename(name) else ""
                if ext in RISKY_EXTS:
                    raise ValidationError(
                        f".ferrodesign contains forbidden file '{name}' Ferrocast never imports"
                    )

                # The header's size is checked before anything is unpacked.
                if info.file_size > max(MAX_DESIGN_MEDIA_BYTES, MAX_DESIGN_JSON_BYTES, MAX_ASSET_BYTES):
                    raise ValidationError(f".ferrodesign entry '{name}' is too large to unpack")
                data = zf.read(info)
                if name == "manifest.json":
                    if len(data) > MAX_DESIGN_JSON_BYTES:
                        raise ValidationError(".ferrodesign manifest.json exceeds size limit")
                    try:
                        manifest = loads_strict(data)
                    except (UnicodeDecodeError, json.JSONDecodeError) as err:
                        raise ValidationError(f".ferrodesign manifest.json isn't valid JSON: {err}") from err
                elif RE_DESIGN_ENTRY.fullmatch(name):
                    if len(data) > MAX_DESIGN_JSON_BYTES:
                        raise ValidationError(f".ferrodesign entry '{name}' exceeds {MAX_DESIGN_JSON_BYTES} bytes")
                    try:
                        design_obj = loads_strict(data)
                    except (UnicodeDecodeError, json.JSONDecodeError) as err:
                        raise ValidationError(f".ferrodesign '{name}' isn't valid JSON: {err}") from err
                    validate_design_object(design_obj, prefix=name)
                    did = design_obj["id"]
                    if did in seen_design_ids:
                        raise ValidationError(f".ferrodesign has duplicate design id '{did}'")
                    seen_design_ids.add(did)
                    designs.append((name, design_obj))
                elif name in ("preview.png", "preview.jpg", "preview.webp"):
                    if len(data) > MAX_ASSET_BYTES:
                        raise ValidationError(f".ferrodesign '{name}' exceeds {MAX_ASSET_BYTES} bytes")
                    expected_mime = EXT_TO_ASSET_MIME["." + ext]
                    if not asset_matches_mime(expected_mime, data):
                        raise ValidationError(f".ferrodesign '{name}' bytes don't match {expected_mime}")
                elif name.startswith("media/"):
                    m = RE_DESIGN_MEDIA.fullmatch(name)
                    if not m:
                        raise ValidationError(
                            f".ferrodesign has unexpected media entry '{name}' Ferrocast never imports"
                        )
                    expected_hash, mext = m.group(1), m.group(2)
                    if mext not in DESIGN_MEDIA_EXT_MIMES:
                        raise ValidationError(f".ferrodesign media '{name}' uses unsupported extension '.{mext}'")
                    if len(data) > MAX_DESIGN_MEDIA_BYTES:
                        raise ValidationError(f".ferrodesign media '{name}' exceeds {MAX_DESIGN_MEDIA_BYTES} bytes")
                    actual_hash = sha256_bytes(data)
                    if actual_hash != expected_hash:
                        raise ValidationError(f".ferrodesign media '{name}' sha256 mismatch")
                    sniffed = sniff_design_media_mime(data)
                    if sniffed is None:
                        raise ValidationError(f".ferrodesign media '{name}' isn't a supported image, sound, or video")
                    media_hashes[name] = (actual_hash, data)
                else:
                    raise ValidationError(
                        f".ferrodesign contains unexpected entry '{name}' Ferrocast never imports"
                    )

            if manifest is None or not isinstance(manifest, dict):
                raise ValidationError(".ferrodesign lacks a valid manifest.json")
            if manifest.get("format") != "ferrodesign":
                raise ValidationError(".ferrodesign manifest.format must be 'ferrodesign'")
            ver = manifest.get("version")
            if not _is_int(ver) or ver < 1:
                raise ValidationError(".ferrodesign manifest.version must be >= 1")
            if ver > 1:
                raise ValidationError(f".ferrodesign format version {ver} is newer than supported (1)")
            if not (1 <= len(designs) <= MAX_DESIGNS_PER_PACK):
                raise ValidationError(f".ferrodesign must hold 1 to {MAX_DESIGNS_PER_PACK} designs (found {len(designs)})")
            max_design_schema = max(int(d["schema"]) for _, d in designs)
            if manifest.get("schema_version") is not None:
                sv = manifest.get("schema_version")
                if not _is_int(sv) or not (1 <= sv <= MAX_DESIGN_SCHEMA) or sv < max_design_schema:
                    raise ValidationError(f".ferrodesign manifest.schema_version {sv!r} is invalid")
            if manifest.get("abilities") is not None:
                _validate_abilities_list(manifest.get("abilities"), ".ferrodesign manifest.abilities")
            files_map = manifest.get("files") or {}
            if isinstance(files_map, dict):
                for fname, entry in files_map.items():
                    if fname not in media_hashes:
                        raise ValidationError(f".ferrodesign manifest lists missing media '{fname}'")
                    if isinstance(entry, dict) and entry.get("sha256") != media_hashes[fname][0]:
                        raise ValidationError(f".ferrodesign manifest sha256 mismatch for '{fname}'")

            return manifest, [d for _, d in designs]
    except zipfile.BadZipFile as err:
        raise ValidationError(f"that file isn't a valid .ferrodesign zip archive ({err})") from err


def check_creator(creator: Any) -> str:
    if not isinstance(creator, dict):
        raise ValidationError("creator entry must be an object")
    cid = creator.get("id")
    if not good_store_id(cid):
        raise ValidationError(f'creator id "{cid}": invalid format')
    check_plain_text("creator.name", creator.get("name"), 60, False)
    handle = check_plain_text("creator.handle", creator.get("handle"), 44, False)
    if not handle.startswith("@") or any(ch.isspace() for ch in handle[1:]):
        raise ValidationError(f'creator.handle: "{handle}" must start with @ without spaces')
    bio = creator.get("bio", "")
    check_plain_text("creator.bio", bio, 280, True)
    links = creator.get("links") or {}
    if not isinstance(links, dict):
        raise ValidationError("creator.links must be an object")
    for key in ("website", "twitch", "youtube", "github"):
        val = links.get(key)
        if val is not None:
            check_creator_link(f"links.{key}", val)
    return cid


def max_package_size_for_format(fmt: str) -> int:
    if fmt == "ferrodesign":
        return MAX_DESIGN_PACKAGE_BYTES
    if fmt == "ferroalert":
        return MAX_ALERT_PACKAGE_BYTES
    if fmt == "ferroplugin":
        return MAX_PLUGIN_PACKAGE_BYTES
    raise ValidationError(f'package.format "{fmt}": unknown format')


def _validate_abilities_list(raw: Any, field: str = "abilities") -> list[str]:
    if not isinstance(raw, list):
        raise ValidationError(f"{field}: must be a list")
    if len(raw) > MAX_ABILITIES_PER_ITEM:
        raise ValidationError(f"{field}: at most {MAX_ABILITIES_PER_ITEM} abilities")
    seen: set[str] = set()
    out: list[str] = []
    for ab in raw:
        if not isinstance(ab, str) or not RE_ABILITY.fullmatch(ab) or ".." in ab:
            raise ValidationError(f'{field}: invalid ability slug "{ab}"')
        if ab in seen:
            raise ValidationError(f'{field}: duplicate ability "{ab}"')
        seen.add(ab)
        out.append(ab)
    return out


def validate_item(
    item: Any,
    creators: set[str],
    store_dir: str | None = None,
    verify_disk_files: bool = True,
) -> str:
    if not isinstance(item, dict):
        raise ValidationError("item must be an object")
    item_id = item.get("id")
    if not good_store_id(item_id):
        raise ValidationError(f'item id "{item_id}": invalid format')
    creator_id = item.get("creator_id")
    if not isinstance(creator_id, str) or creator_id not in creators:
        raise ValidationError(f'creator_id "{creator_id}": unknown creator')
    is_core = item.get("core", False)
    if not isinstance(is_core, bool):
        raise ValidationError("core: must be true or false")
    if is_core:
        if not item_id.startswith("builtin."):
            raise ValidationError(f'core item "{item_id}": id must start with "builtin."')
        if creator_id != "ferrocast":
            raise ValidationError(f'core item "{item_id}": creator_id must be "ferrocast"')
    elif item_id.startswith("builtin."):
        raise ValidationError(f'item id "{item_id}": builtin.* is reserved for core items')
    check_plain_text("title", item.get("title"), 60, False)
    check_plain_text("summary", item.get("summary"), 200, False)
    check_version("version", item.get("version"))
    check_plain_text("license", item.get("license"), 40, False)

    if item.get("min_app_version") is not None:
        check_version("min_app_version", item.get("min_app_version"))

    schema_version = item.get("schema_version", 1)
    if not _is_int(schema_version) or not (1 <= schema_version <= MAX_DESIGN_SCHEMA):
        raise ValidationError(f"schema_version: must be 1..={MAX_DESIGN_SCHEMA} (got {schema_version!r})")

    if item.get("abilities") is not None:
        _validate_abilities_list(item.get("abilities"), "abilities")

    tags = item.get("tags", [])
    if not isinstance(tags, list):
        raise ValidationError("tags: must be a list")
    if len(tags) > MAX_TAGS_PER_ITEM:
        raise ValidationError(f"tags: at most {MAX_TAGS_PER_ITEM} tags")
    for tag in tags:
        if not isinstance(tag, str) or not RE_TAG.fullmatch(tag):
            raise ValidationError(f'tags: bad tag "{tag}"')

    kind = item.get("kind")
    if kind not in STORE_CATEGORIES:
        raise ValidationError(f'kind "{kind}": must be one of {", ".join(STORE_CATEGORIES)}')

    pkg = item.get("package")
    if not isinstance(pkg, dict):
        raise ValidationError("package: missing or not an object")
    pkg_fmt = pkg.get("format")
    if pkg_fmt not in PACKAGE_FORMATS:
        raise ValidationError(f'package.format "{pkg_fmt}": must be ferrodesign, ferroalert, or ferroplugin')
    if (kind, pkg_fmt) not in ALLOWED_CATEGORY_FORMAT:
        raise ValidationError(f'kind "{kind}" cannot use package format "{pkg_fmt}"')
    if is_core and kind == "plugin":
        raise ValidationError(f'core item "{item_id}": core item cannot be a plugin')
    if is_core and pkg_fmt != "ferrodesign":
        raise ValidationError(f'core item "{item_id}": package format must be ferrodesign')

    if kind == "plugin":
        pk = item.get("plugin_kind") or ""
        if not isinstance(pk, str) or pk not in PLUGIN_KINDS:
            raise ValidationError(f'plugin_kind "{pk}": must be effect, logic or panel')
        if not good_plugin_id(item.get("plugin_id")):
            raise ValidationError("plugin_id: plugin's own id (like dev.you.name) is required")
        p_actions = item.get("plugin_actions") or []
        if not isinstance(p_actions, list):
            raise ValidationError("plugin_actions: must be a list")
        if pk == "effect" and len(p_actions) > 0:
            raise ValidationError("plugin_actions: effect shaders cannot request actions")
        for act in p_actions:
            if not isinstance(act, str) or act not in PLUGIN_ACTIONS:
                raise ValidationError(f'plugin_actions: "{act}" isn\'t allowed')

    alert_events = item.get("alert_events") or []
    if not isinstance(alert_events, list):
        raise ValidationError("alert_events: must be a list")
    for ev in alert_events:
        if not isinstance(ev, str) or ev not in EVENT_KEYS:
            raise ValidationError(f'alert_events: unknown event key "{ev}"')

    pkg_url = check_file_url("package.url", pkg.get("url"))
    pkg_sha = check_sha256("package.sha256", pkg.get("sha256"))
    pkg_size = pkg.get("size")
    max_pkg = max_package_size_for_format(pkg_fmt)
    if not _is_int(pkg_size) or not (1 <= pkg_size <= max_pkg):
        raise ValidationError(f"package.size {pkg_size}: must be 1..={max_pkg}")

    if verify_disk_files and store_dir and is_relative_catalog_path(pkg_url):
        pkg_path = _resolve_inside(store_dir, pkg_url, "package.url")
        if not os.path.isfile(pkg_path):
            raise ValidationError(f'package.url "{pkg_url}": file not found in repository')
        pkg_bytes = _read_bytes(pkg_path, max_pkg, f'package "{pkg_url}"')
        if len(pkg_bytes) != pkg_size:
            raise ValidationError(
                f'package.size for "{pkg_url}": expected {pkg_size}, actual file is {len(pkg_bytes)} bytes'
            )
        if sha256_bytes(pkg_bytes) != pkg_sha:
            raise ValidationError(f'package.sha256 mismatch for "{pkg_url}"')
        if pkg_fmt == "ferrodesign":
            _, designs = inspect_design_archive(pkg_bytes)
            max_archive_schema = max(int(d["schema"]) for d in designs)
            if "schema_version" in item and schema_version < max_archive_schema:
                raise ValidationError(
                    f'schema_version ({schema_version}) is below package design schema ({max_archive_schema})'
                )
        elif pkg_fmt == "ferroalert":
            inspect_alert_bundle(pkg_bytes)

    assets = item.get("assets", [])
    if not isinstance(assets, list):
        raise ValidationError("assets: must be a list")
    if len(assets) > MAX_ASSETS_PER_ITEM:
        raise ValidationError(f"assets: at most {MAX_ASSETS_PER_ITEM} companion assets")
    seen_asset_names: set[str] = set()
    for asset in assets:
        if not isinstance(asset, dict):
            raise ValidationError("asset: must be an object")
        aname = check_plain_text("asset.name", asset.get("name"), 64, False)
        if "/" in aname or "\\" in aname or aname in (".", "..") or aname in seen_asset_names:
            raise ValidationError(f'asset.name "{aname}": invalid or duplicate')
        seen_asset_names.add(aname)
        role = asset.get("role")
        if role not in ("preview", "media"):
            raise ValidationError(f'asset.role "{role}": invalid')
        aurl = check_file_url("asset.url", asset.get("url"))
        asha = check_sha256("asset.sha256", asset.get("sha256"))
        asize = asset.get("size")
        if not _is_int(asize) or not (1 <= asize <= MAX_ASSET_BYTES):
            raise ValidationError(f"asset.size {asize}: must be 1..={MAX_ASSET_BYTES}")
        amime = asset.get("mime")
        if not isinstance(amime, str) or amime not in ASSET_MIME_TYPES:
            raise ValidationError(f'asset.mime "{amime}": unsupported')
        if verify_disk_files and store_dir and is_relative_catalog_path(aurl):
            apath = _resolve_inside(store_dir, aurl, "asset.url")
            if not os.path.isfile(apath):
                raise ValidationError(f'asset.url "{aurl}": file not found in repository')
            abytes = _read_bytes(apath, MAX_ASSET_BYTES, f'asset "{aurl}"')
            if len(abytes) != asize:
                raise ValidationError(
                    f'asset.size for "{aurl}": expected {asize}, actual file is {len(abytes)} bytes'
                )
            if sha256_bytes(abytes) != asha:
                raise ValidationError(f'asset.sha256 mismatch for "{aurl}"')
            if not asset_matches_mime(amime, abytes):
                raise ValidationError(f'asset "{aurl}" bytes do not match declared MIME "{amime}"')

    stats = item.get("stats")
    if not isinstance(stats, dict):
        raise ValidationError("stats: missing or not an object")
    if not _is_int(stats.get("installs")) or stats["installs"] < 0:
        raise ValidationError("stats.installs: must be a non-negative integer")
    rating_avg = stats.get("rating_avg")
    if not _is_num(rating_avg) or not (0.0 <= float(rating_avg) <= 5.0):
        raise ValidationError("stats.rating_avg: must be 0.0..=5.0")
    if not _is_int(stats.get("rating_count")) or stats["rating_count"] < 0:
        raise ValidationError("stats.rating_count: must be a non-negative integer")

    preview = item.get("preview")
    if not isinstance(preview, dict):
        raise ValidationError("preview: missing or not an object")
    palette = preview.get("palette")
    if not isinstance(palette, list) or len(palette) != 3:
        raise ValidationError("preview.palette: must have exactly 3 colours")
    for col in palette:
        if not is_color(col):
            raise ValidationError(f'preview.palette: "{col}" isn\'t a valid colour')
    if preview.get("style") not in STYLE_TAGS:
        raise ValidationError(f'preview.style "{preview.get("style")}": invalid')
    if preview.get("motion") not in MOTION_TAGS:
        raise ValidationError(f'preview.motion "{preview.get("motion")}": invalid')
    if preview.get("headline") is not None:
        check_plain_text("preview.headline", preview.get("headline"), 80, True)
    if preview.get("subline") is not None:
        check_plain_text("preview.subline", preview.get("subline"), 120, True)
    if preview.get("layers_hint") is not None:
        lh = preview.get("layers_hint")
        if not _is_int(lh) or lh < 0:
            raise ValidationError("preview.layers_hint: must be a non-negative integer")
    if preview.get("scenes_hint") is not None:
        sh = preview.get("scenes_hint")
        if not _is_int(sh) or sh < 0:
            raise ValidationError("preview.scenes_hint: must be a non-negative integer")
    if preview.get("has_alerts") is not None and not isinstance(preview.get("has_alerts"), bool):
        raise ValidationError("preview.has_alerts: must be true or false")
    if is_core and preview.get("design") is None:
        raise ValidationError(f'core item "{item_id}": preview.design is required')
    if preview.get("design") is not None:
        pd = validate_design_object(preview["design"], prefix="preview.design", allow_builtin=is_core)
        if is_core:
            if pd.get("id") != item_id:
                raise ValidationError(f'core item "{item_id}": preview.design.id must match item id')
            expected_pd_kind = CORE_ITEM_KIND_TO_DESIGN_KIND.get(kind)
            if pd.get("kind") != expected_pd_kind:
                raise ValidationError(
                    f'core item "{item_id}": preview.design.kind "{pd.get("kind")}" '
                    f'must be "{expected_pd_kind}" for item kind "{kind}"'
                )
        if "schema_version" in item and schema_version < int(pd["schema"]):
            raise ValidationError(
                f'schema_version ({schema_version}) is below preview.design.schema ({pd["schema"]})'
            )
    if preview.get("custom_alert") is not None:
        ca = preview["custom_alert"]
        if not isinstance(ca, dict):
            raise ValidationError("preview.custom_alert: must be an object")
        validate_variation(
            {
                "id": item_id,
                "name": item_id,
                "custom_enabled": True,
                "title": "{name}",
                "body": "{message}",
                "html": ca.get("html", ""),
                "css": ca.get("css", ""),
                "fields": ca.get("fields", []),
                "field_values": ca.get("field_values", {}),
            }
        )
    return item_id


def validate_catalog(
    cat: Any,
    store_dir: str | None = None,
    previous_generated_at: int | None = None,
    verify_disk_files: bool = True,
) -> None:
    if not isinstance(cat, dict):
        raise ValidationError("store-catalog.json root must be a JSON object")
    if cat.get("version") != 1:
        raise ValidationError(f"catalog version ({cat.get('version')}) isn't supported; must be 1")
    gen_at = cat.get("generated_at")
    if not _is_int(gen_at) or gen_at < 0:
        raise ValidationError("generated_at: must be a non-negative integer timestamp in ms")
    if previous_generated_at is not None and gen_at < previous_generated_at:
        raise ValidationError(
            f"generated_at ({gen_at}) cannot go backwards below floor ({previous_generated_at})"
        )

    creators = cat.get("creators")
    items = cat.get("items")
    if not isinstance(creators, list) or not isinstance(items, list):
        raise ValidationError("catalog 'creators' and 'items' must be arrays")
    if len(creators) > MAX_CREATORS:
        raise ValidationError(f"catalog has {len(creators)} creators; max is {MAX_CREATORS}")
    if len(items) > MAX_ITEMS:
        raise ValidationError(f"catalog has {len(items)} items; max is {MAX_ITEMS}")

    creator_ids: set[str] = set()
    for creator in creators:
        cid = check_creator(creator)
        if cid in creator_ids:
            raise ValidationError(f"duplicate creator '{cid}'")
        creator_ids.add(cid)

    item_ids: set[str] = set()
    for item in items:
        iid = validate_item(item, creator_ids, store_dir=store_dir, verify_disk_files=verify_disk_files)
        if iid in item_ids:
            raise ValidationError(f"duplicate item '{iid}'")
        item_ids.add(iid)

    pulled = cat.get("pulled", [])
    if not isinstance(pulled, list):
        raise ValidationError("catalog 'pulled' must be an array")
    if len(pulled) > MAX_PULLED:
        raise ValidationError(f"catalog has {len(pulled)} pulled entries; max is {MAX_PULLED}")
    pulled_ids: set[str] = set()
    for entry in pulled:
        if not isinstance(entry, dict):
            raise ValidationError("pulled entry must be an object")
        pid = entry.get("id")
        if not good_store_id(pid):
            raise ValidationError(f'pulled id "{pid}": invalid format')
        if pid == DEFAULT_ALERT_ID:
            raise ValidationError(f"cannot pull {DEFAULT_ALERT_ID}: it is the built-in default alert")
        if pid in pulled_ids:
            raise ValidationError(f"duplicate pulled entry '{pid}'")
        if pid in item_ids:
            raise ValidationError(f"pulled item '{pid}' cannot also appear in 'items'")
        pulled_ids.add(pid)
        if "reason" in entry:
            check_plain_text("pulled.reason", entry["reason"], 200, True)
        if "pulled_at" in entry:
            pat = entry["pulled_at"]
            if not _is_int(pat) or pat < 0:
                raise ValidationError(f"pulled '{pid}': pulled_at must be a non-negative integer timestamp in ms")

    revoked = cat.get("revoked_key_hashes", [])
    if not isinstance(revoked, list):
        raise ValidationError("catalog 'revoked_key_hashes' must be an array")
    if len(revoked) > MAX_REVOKED_KEYS:
        raise ValidationError(f"catalog has {len(revoked)} revoked_key_hashes; max is {MAX_REVOKED_KEYS}")
    for h in revoked:
        check_sha256("revoked_key_hashes", h)

    serialized = catalog_bytes(cat)
    if len(serialized) > MAX_CATALOG_BYTES:
        raise ValidationError(
            f"catalog JSON is {len(serialized)} bytes; max is {MAX_CATALOG_BYTES} bytes"
        )


def _resolve_inside(store_dir: str, rel_path: str, label: str) -> str:
    """The absolute path of `rel_path` inside the store, or a refusal.

    Symlinks anywhere below the store root are refused: a link could make one item's file
    stand in for another's, and cleaning up one item would then delete the other's file.
    """
    root = os.path.realpath(store_dir)
    walk = root
    for part in rel_path.split("/"):
        walk = os.path.join(walk, part)
        if os.path.islink(walk):
            raise ValidationError(f'{label} "{rel_path}": symlinks aren\'t allowed in the store')
    target = os.path.realpath(os.path.join(root, rel_path))
    if target != root and not target.startswith(root + os.sep):
        raise ValidationError(f'{label} "{rel_path}": escapes store directory')
    return target


def _read_bytes(path: str, limit: int, what: str | None = None) -> bytes:
    """Read a file, never more than `limit` bytes (+1 to tell it is too big), closing it at once."""
    with open(path, "rb") as f:
        data = f.read(limit + 1)
    if len(data) > limit:
        raise ValidationError(f"{what or path} is over the {limit} byte limit")
    return data


def _file_has_bytes(path: str, data: bytes) -> bool:
    """Whether `path` is a file holding exactly `data` (reads no more than len(data)+1 bytes)."""
    if not os.path.isfile(path):
        return False
    with open(path, "rb") as f:
        return f.read(len(data) + 1) == data


def _load_catalog(store_dir: str) -> tuple[str, dict[str, Any]]:
    path = os.path.join(store_dir, CATALOG_FILENAME)
    if not os.path.isfile(path):
        raise ValidationError(f"no {CATALOG_FILENAME} found in {store_dir}")
    raw = _read_bytes(path, MAX_CATALOG_BYTES, CATALOG_FILENAME)
    try:
        cat = loads_strict(raw)
    except (UnicodeDecodeError, json.JSONDecodeError) as err:
        raise ValidationError(f"{CATALOG_FILENAME} isn't readable UTF-8 JSON: {err}") from err
    return path, cat


def _bump_generated_at(previous: int, now_ms: int | None = None) -> int:
    cur = int(time.time() * 1000) if now_ms is None else now_ms
    return max(previous + 1, cur)


def _preflight_signing_key(key_path: str, no_sign: bool) -> None:
    if no_sign:
        return
    if not os.path.isfile(key_path):
        raise ValidationError(
            f"no catalog key at {key_path} (make one: cargo tauri signer generate -w {key_path})"
        )


def _absolute_key_path(key: str) -> str:
    """The signer runs in another directory, so the key path must not depend on ours."""
    return os.path.abspath(os.path.expanduser(key))


def _sign_staged_catalog(stage_dir: str, key_path: str) -> bytes:
    """Signs `stage_dir/store-catalog.json`; the signature lands beside it. Returns its bytes.

    The signer runs in `stage_dir` with the plain file name so minisign's trusted comment names
    `store-catalog.json`. Nothing in the store itself is touched.
    """
    _preflight_signing_key(key_path, False)
    sig_path = os.path.join(stage_dir, SIGNATURE_FILENAME)
    env = os.environ.copy()
    cargo_bin = os.path.expanduser("~/.cargo/bin")
    existing_path = env.get("PATH", "")
    path_parts = [p for p in existing_path.split(os.pathsep) if p]
    if cargo_bin not in path_parts:
        env["PATH"] = f"{cargo_bin}{os.pathsep}{existing_path}" if existing_path else cargo_bin

    proc = subprocess.run(
        ["cargo", "tauri", "signer", "sign", "-f", key_path, CATALOG_FILENAME],
        cwd=stage_dir,
        env=env,
    )
    if proc.returncode != 0 or not os.path.isfile(sig_path):
        raise ValidationError(
            "signing failed: cargo tauri signer did not produce store-catalog.json.sig "
            "(the store was not changed)"
        )
    if os.path.getsize(sig_path) > MAX_SIG_BYTES:
        raise ValidationError(f"{SIGNATURE_FILENAME} exceeds {MAX_SIG_BYTES} byte limit")
    return _read_bytes(sig_path, MAX_SIG_BYTES, SIGNATURE_FILENAME)


@contextlib.contextmanager
def _store_lock(store_dir: str) -> Iterator[None]:
    """One mutating run at a time per store: the lock covers load, change, write and sign."""
    deadline = time.monotonic() + LOCK_WAIT_SECONDS
    busy = ValidationError(
        f"another store-add run is changing {store_dir}; wait for it to finish and run this again"
    )
    if fcntl is not None:
        fd = os.open(store_dir, os.O_RDONLY)
        try:
            while True:
                try:
                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except OSError as err:
                    if err.errno not in (errno.EAGAIN, errno.EACCES):
                        raise
                    if time.monotonic() >= deadline:
                        raise busy from None
                    time.sleep(0.05)
            try:
                yield
            finally:
                fcntl.flock(fd, fcntl.LOCK_UN)
        finally:
            os.close(fd)
        return
    import msvcrt  # pragma: no cover - Windows: no directory locks, so use a lock file

    lock_path = os.path.join(store_dir, ".store-add.lock")  # pragma: no cover
    with open(lock_path, "a+b") as lock_file:  # pragma: no cover
        while True:
            try:
                msvcrt.locking(lock_file.fileno(), msvcrt.LK_NBLCK, 1)  # type: ignore[attr-defined]
                break
            except OSError:
                if time.monotonic() >= deadline:
                    raise busy from None
                time.sleep(0.05)
        try:
            yield
        finally:
            lock_file.seek(0)
            msvcrt.locking(lock_file.fileno(), msvcrt.LK_UNLCK, 1)  # type: ignore[attr-defined]


def _atomic_write(dest: str, data: bytes) -> None:
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    tmp = f"{dest}.tmp.{os.getpid()}"
    try:
        with open(tmp, "wb") as f:
            f.write(data)
        os.replace(tmp, dest)
    finally:
        if os.path.lexists(tmp):
            os.remove(tmp)


class PublishResult:
    """What a committed change did to the store, in store-relative paths."""

    def __init__(self) -> None:
        self.written: list[str] = []
        self.deleted: list[str] = []
        self.leftover: list[str] = []
        self.signed = False


def _publish_change(
    store_dir: str,
    next_cat: dict[str, Any],
    key_path: str,
    no_sign: bool,
    previous_generated_at: int,
    writes: dict[str, bytes],
    delete_candidates: set[str],
    keep: set[str],
) -> PublishResult:
    """Puts a change in the store so that a failure at any step leaves it as it was.

    1. The candidate catalog is written and (unless `no_sign`) signed in a staging directory
       inside the store, under its final name. A signing failure ends here: nothing changed.
    2. New package and asset files are written (anything they replace is backed up) and the
       whole store is checked on disk against the candidate catalog.
    3. Catalog and signature are put in place together.
    4. Only then are files nothing refers to any more removed. A step before this one that
       fails puts everything back.
    """
    result = PublishResult()
    new_catalog = catalog_bytes(next_cat)
    warn_if_catalog_large(len(new_catalog))
    staging = tempfile.mkdtemp(prefix=".store-add-", dir=store_dir)
    rollback_failed = False
    try:
        stage_catalog = os.path.join(staging, CATALOG_FILENAME)
        with open(stage_catalog, "wb") as f:
            f.write(new_catalog)
        sig_bytes = None if no_sign else _sign_staged_catalog(staging, key_path)

        backup = os.path.join(staging, "backup")
        os.mkdir(backup)
        undo: list[Callable[[], None]] = []

        def keep_backup(dest: str, rel: str) -> None:
            """Remember how to put `dest` back: its old bytes, or its absence."""
            if os.path.lexists(dest):
                saved = os.path.join(backup, rel.replace("/", "__"))
                shutil.copyfile(dest, saved)
                undo.append(lambda d=dest, sv=saved: _atomic_write(d, _read_bytes(sv, MAX_DESIGN_PACKAGE_BYTES)))
            else:
                undo.append(lambda d=dest: os.path.lexists(d) and os.remove(d))

        try:
            for rel in sorted(writes):
                dest = _resolve_inside(store_dir, rel, "write path")
                if _file_has_bytes(dest, writes[rel]):
                    continue
                keep_backup(dest, rel)
                _atomic_write(dest, writes[rel])
                result.written.append(rel)

            # The staged catalog is checked against the files as they now are on disk.
            validate_catalog(
                next_cat,
                store_dir=store_dir,
                previous_generated_at=previous_generated_at,
                verify_disk_files=True,
            )

            cat_dest = os.path.join(store_dir, CATALOG_FILENAME)
            keep_backup(cat_dest, CATALOG_FILENAME)
            os.replace(stage_catalog, cat_dest)
            result.written.append(CATALOG_FILENAME)
            if sig_bytes is not None:
                sig_dest = os.path.join(store_dir, SIGNATURE_FILENAME)
                keep_backup(sig_dest, SIGNATURE_FILENAME)
                _atomic_write(sig_dest, sig_bytes)
                result.written.append(SIGNATURE_FILENAME)
                result.signed = True
        except BaseException:
            problems: list[str] = []
            for action in reversed(undo):
                try:
                    action()
                except Exception as err:  # keep undoing the rest, then say what stayed
                    problems.append(str(err))
            if problems:
                # The backup folder holds the old bytes: keep it, so they can be put back by hand.
                rollback_failed = True
                print(
                    "store-add: could not put everything back: "
                    + "; ".join(problems)
                    + f". The old files are kept in {backup}",
                    file=sys.stderr,
                )
            raise

        result.deleted, result.leftover = _delete_unreferenced_files(store_dir, delete_candidates, keep)
        return result
    finally:
        if not rollback_failed:
            shutil.rmtree(staging, ignore_errors=True)


def _print_git_next_steps(store_dir: str, message: str, result: PublishResult) -> None:
    paths = sorted(set(result.written) | set(result.deleted))
    git = ["git", "-C", store_dir]
    print("\nNext steps (never pushed automatically; review and run manually):")
    print(f"  {shlex.join(git + ['status'])}")
    print(f"  {shlex.join(git + ['add', '--'] + paths)}")
    print(f"  {shlex.join(git + ['commit', '-m', message])}")
    print(f"  {shlex.join(git + ['push'])}")
    if not result.signed:
        sig_state = "is stale" if os.path.exists(os.path.join(store_dir, SIGNATURE_FILENAME)) else "is missing"
        print(
            f"\nWARNING: {SIGNATURE_FILENAME} {sig_state}: it was not made for this {CATALOG_FILENAME} "
            "(--no-sign). The app refuses an unsigned catalog. Sign it as it is with "
            f"`store-add.py sign` (it does not repeat the change), and commit this run's files "
            "together with the signature."
        )
    if result.leftover:
        print(
            "\nWARNING: these files are no longer used but could not be deleted; remove them by hand: "
            + ", ".join(result.leftover),
            file=sys.stderr,
        )


def _infer_asset_entry(store_dir: str, item_id: str, src_path: str, role: str) -> tuple[dict[str, Any], str, bytes]:
    if not os.path.isfile(src_path):
        raise ValidationError(f"asset file not found: {src_path}")
    data = _read_bytes(src_path, MAX_ASSET_BYTES, f'asset "{src_path}"')
    if not (1 <= len(data) <= MAX_ASSET_BYTES):
        raise ValidationError(f'asset "{src_path}" is {len(data)} bytes; must be 1..={MAX_ASSET_BYTES}')
    mime = sniff_asset_mime(data)
    if mime is None:
        raise ValidationError(
            f'asset "{src_path}": unsupported or disguised file (must be real PNG, JPEG, WebP, GIF, MP3, OGG, or WAV)'
        )
    ext = os.path.splitext(src_path)[1].lower()
    expected_from_ext = EXT_TO_ASSET_MIME.get(ext)
    if expected_from_ext and expected_from_ext != mime:
        raise ValidationError(
            f'asset "{src_path}": extension "{ext}" expects {expected_from_ext}, but bytes are {mime}'
        )
    base_name = os.path.basename(src_path)
    check_plain_text("asset.name", base_name, 64, False)
    safe_base = re.sub(r"[^A-Za-z0-9._-]", "-", base_name)
    rel_url = f"assets/{item_id}-{safe_base}"
    if not is_relative_catalog_path(rel_url):
        raise ValidationError(f'asset target path "{rel_url}" contains invalid characters')
    _resolve_inside(store_dir, rel_url, "asset.url")
    entry = {
        "name": base_name,
        "role": role,
        "url": rel_url,
        "sha256": sha256_bytes(data),
        "size": len(data),
        "mime": mime,
    }
    return entry, rel_url, data


def _package_rel_url(item_id: str, version: str, fmt: str) -> str:
    """`packages/<id>-<version>.<fmt>`. A version's `+build` can't sit in a catalog path, so `+`
    becomes `_`, which no version contains (so two versions never share a file name)."""
    return f"packages/{item_id}-{version.replace('+', '_')}.{fmt}"


def _plan_writes(
    store_dir: str, other_items: list[dict[str, Any]], candidates: list[tuple[str, bytes]]
) -> dict[str, bytes]:
    """The files to write, after every destination has been checked, before anything is written.

    Two files may share a destination only when their bytes are identical (then it is one file).
    Paths that differ only by letter case count as the same place (macOS and Windows). A
    destination that another item's catalog entry already uses must hold the same bytes.
    """
    taken: dict[str, str] = {p.casefold(): p for p in _referenced_local_paths(other_items)}
    seen: dict[str, tuple[str, bytes]] = {}
    to_write: dict[str, bytes] = {}
    for rel, data in candidates:
        key = rel.casefold()
        if key in seen:
            first_rel, first_data = seen[key]
            if first_rel != rel or first_data != data:
                raise ValidationError(
                    f'"{rel}" and "{first_rel}" would be saved at the same place with different content; '
                    "rename one of the files"
                )
            continue
        seen[key] = (rel, data)
        if key in taken:
            other = taken[key]
            dest = _resolve_inside(store_dir, other, "asset.url")
            same = other == rel and _file_has_bytes(dest, data)
            if not same:
                raise ValidationError(
                    f'"{rel}" is already used by another item ("{other}") with different content; '
                    "rename the file or the id"
                )
            continue  # the same bytes are already in the store: reuse that file
        to_write[rel] = data
    return to_write


def _referenced_local_paths(items: Any) -> set[str]:
    paths: set[str] = set()
    if not isinstance(items, list):
        return paths
    for it in items:
        if not isinstance(it, dict):
            continue
        pkg = it.get("package")
        pkg_url = pkg.get("url") if isinstance(pkg, dict) else None
        if isinstance(pkg_url, str) and is_relative_catalog_path(pkg_url):
            paths.add(pkg_url)
        assets = it.get("assets", [])
        if isinstance(assets, list):
            for asset in assets:
                if not isinstance(asset, dict):
                    continue
                aurl = asset.get("url")
                if isinstance(aurl, str) and is_relative_catalog_path(aurl):
                    paths.add(aurl)
    return paths


def _delete_unreferenced_files(
    store_dir: str, candidates: set[str], still_referenced: set[str]
) -> tuple[list[str], list[str]]:
    """Removes files no item uses any more → (deleted, failed). Only the directory entry is
    removed (`os.remove`), and a path any remaining item uses, in any letter case, is kept."""
    deleted: list[str] = []
    failed: list[str] = []
    kept = {p.casefold() for p in still_referenced}
    for rel in sorted(candidates):
        if rel in still_referenced or rel.casefold() in kept:
            continue
        try:
            target = _resolve_inside(store_dir, rel, "cleanup path")
            if os.path.isfile(target):
                os.remove(target)
                deleted.append(rel)
        except (OSError, ValidationError):
            failed.append(rel)
    return deleted, failed


def _parse_tags(raw_tags: list[str] | None) -> list[str]:
    if not raw_tags:
        return []
    out: list[str] = []
    for chunk in raw_tags:
        for part in chunk.split(","):
            t = part.strip()
            if t:
                out.append(t)
    return out


def _sort_items(items: list[dict[str, Any]]) -> list[dict[str, Any]]:
    return sorted(
        items,
        key=lambda it: (
            not bool(it.get("featured", False)),
            str(it.get("title", "")).lower(),
            str(it.get("id", "")),
        ),
    )


def _git_show_bounded(store_dir: str, commit: str, rel_path: str, limit: int, label: str) -> bytes:
    spec = f"{commit}:{rel_path}"
    proc = subprocess.Popen(
        ["git", "-C", store_dir, "show", spec],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        assert proc.stdout is not None and proc.stderr is not None
        data = proc.stdout.read(limit + 1)
        if len(data) > limit:
            proc.kill()
            proc.wait()
            raise ValidationError(f"{label} in {commit} is over the {limit} byte limit")
        err_bytes = proc.stderr.read(4096)
        rc = proc.wait()
        if rc != 0:
            msg = err_bytes.decode("utf-8", errors="replace").strip() or f"missing {spec}"
            raise ValidationError(f"git show {spec} failed: {msg}")
        return data
    finally:
        if proc.stdout:
            proc.stdout.close()
        if proc.stderr:
            proc.stderr.close()


def _sync_one_builtin_item(
    exp_item: Any,
    export_dir: str,
    store_dir: str,
    existing: dict[str, Any] | None,
    pulled_ids: set[str],
    next_generated_at: int,
    pending_writes: list[tuple[str, bytes]],
    skip_pulled: bool,
) -> tuple[dict[str, Any] | None, str]:
    """Validates and normalizes one exported built-in item -> (item_or_None, status)."""
    if not isinstance(exp_item, dict):
        raise ValidationError("export catalog item must be an object")
    item_id = exp_item.get("id")
    if not good_store_id(item_id) or not str(item_id).startswith("builtin."):
        raise ValidationError(f'core built-in id "{item_id}": must be a valid store id starting with "builtin."')
    if exp_item.get("creator_id") != "ferrocast":
        raise ValidationError(f'core built-in "{item_id}": creator_id must be "ferrocast"')
    if item_id in pulled_ids:
        if skip_pulled:
            return None, "skipped_pulled"
        raise ValidationError(f'core built-in "{item_id}" is in pulled; pass --skip-pulled or unpull first')
    if existing is not None and not existing.get("core"):
        raise ValidationError(f'item "{item_id}" already exists in store as a non-core item')

    pkg = exp_item.get("package")
    if not isinstance(pkg, dict) or pkg.get("format") != "ferrodesign":
        raise ValidationError(f'core built-in "{item_id}": package.format must be "ferrodesign"')
    pkg_url = pkg.get("url")
    if not isinstance(pkg_url, str) or not is_relative_catalog_path(pkg_url):
        raise ValidationError(f'core built-in "{item_id}": package.url must be a catalog-relative path')
    pkg_path = _resolve_inside(export_dir, pkg_url, f'export package "{pkg_url}"')
    if not os.path.isfile(pkg_path):
        raise ValidationError(f'core built-in "{item_id}": package not found in export ({pkg_url})')
    pkg_bytes = _read_bytes(pkg_path, MAX_DESIGN_PACKAGE_BYTES, f'export package "{pkg_url}"')
    if len(pkg_bytes) != pkg.get("size"):
        raise ValidationError(f'core built-in "{item_id}": package size mismatch for "{pkg_url}"')
    pkg_sha = sha256_bytes(pkg_bytes)
    if pkg_sha != pkg.get("sha256"):
        raise ValidationError(f'core built-in "{item_id}": package sha256 mismatch for "{pkg_url}"')
    manifest, designs = inspect_design_archive(pkg_bytes)
    _resolve_inside(store_dir, pkg_url, "package.url")
    pending_writes.append((pkg_url, pkg_bytes))

    exp_preview = exp_item.get("preview")
    if not isinstance(exp_preview, dict):
        raise ValidationError(f'core built-in "{item_id}": missing preview object')
    preview_obj = copy.deepcopy(exp_preview)
    raw_design = preview_obj.get("design")
    preview_design = copy.deepcopy(raw_design) if raw_design is not None else copy.deepcopy(designs[0])
    if not isinstance(preview_design, dict):
        raise ValidationError(f'core built-in "{item_id}": preview.design must be a JSON object')
    preview_design["id"] = item_id
    preview_design["built_in"] = True
    if not isinstance(preview_design.get("origin"), dict) or preview_design["origin"].get("type") != "built_in":
        preview_design["origin"] = {"type": "built_in", "from": None}
    if _design_has_brand_layer(preview_design):
        preview_design["branded"] = True
    else:
        preview_design["branded"] = bool(preview_design.get("branded", False))
    validate_design_object(preview_design, prefix=f"{item_id}.preview.design", allow_builtin=True)
    preview_obj["design"] = preview_design

    max_design_schema = max(max(int(d["schema"]) for d in designs), int(preview_design["schema"]))
    if manifest.get("schema_version") is not None:
        max_design_schema = max(max_design_schema, int(manifest["schema_version"]))
    raw_sv = exp_item.get("schema_version")
    if raw_sv is not None:
        if not _is_int(raw_sv) or not (1 <= raw_sv <= MAX_DESIGN_SCHEMA):
            raise ValidationError(
                f'core built-in "{item_id}": schema_version {raw_sv!r} must be 1..={MAX_DESIGN_SCHEMA}'
            )
        schema_version = max(int(raw_sv), max_design_schema)
    else:
        schema_version = max_design_schema
    if not (1 <= schema_version <= MAX_DESIGN_SCHEMA):
        raise ValidationError(f'core built-in "{item_id}": schema_version {schema_version} exceeds {MAX_DESIGN_SCHEMA}')

    exp_assets = exp_item.get("assets") or []
    if not isinstance(exp_assets, list):
        raise ValidationError(f'core built-in "{item_id}": assets must be a list')
    if exp_assets:
        new_assets = copy.deepcopy(exp_assets)
        for asset in new_assets:
            if not isinstance(asset, dict) or not isinstance(asset.get("url"), str) or not is_relative_catalog_path(asset["url"]):
                raise ValidationError(f'core built-in "{item_id}": invalid exported asset entry')
            apath = _resolve_inside(export_dir, asset["url"], f'export asset "{asset["url"]}"')
            if not os.path.isfile(apath):
                raise ValidationError(f'core built-in "{item_id}": asset "{asset["url"]}" missing from export')
            abytes = _read_bytes(apath, MAX_ASSET_BYTES, f'export asset "{asset["url"]}"')
            if len(abytes) != asset.get("size") or sha256_bytes(abytes) != asset.get("sha256"):
                raise ValidationError(f'core built-in "{item_id}": asset "{asset["url"]}" size/sha256 mismatch')
            _resolve_inside(store_dir, asset["url"], "asset.url")
            pending_writes.append((asset["url"], abytes))
    elif existing is not None:
        new_assets = copy.deepcopy(existing.get("assets", []))
    else:
        new_assets = []

    featured = bool(exp_item.get("featured", False)) or (bool(existing.get("featured", False)) if existing else False)
    stats = (
        copy.deepcopy(existing["stats"])
        if existing and isinstance(existing.get("stats"), dict)
        else copy.deepcopy(exp_item.get("stats") or {"installs": 0, "rating_avg": 0.0, "rating_count": 0})
    )
    created_at = (
        int(existing["created_at"])
        if existing and _is_int(existing.get("created_at")) and existing["created_at"] > 0
        else next_generated_at
    )

    raw_tags = exp_item.get("tags")
    if raw_tags is not None and not isinstance(raw_tags, list):
        raise ValidationError(f'core built-in "{item_id}": tags must be a list')

    candidate: dict[str, Any] = {
        "id": item_id,
        "kind": exp_item.get("kind"),
        "title": exp_item.get("title"),
        "summary": exp_item.get("summary"),
        "version": exp_item.get("version"),
        "creator_id": "ferrocast",
        "core": True,
        "schema_version": schema_version,
        "tags": list(raw_tags or []),
        "license": exp_item.get("license"),
        "sandboxed": bool(exp_item.get("sandboxed", False)),
        "featured": featured,
        "created_at": created_at,
        "updated_at": next_generated_at,
        "package": {
            "format": "ferrodesign",
            "url": pkg_url,
            "sha256": pkg_sha,
            "size": len(pkg_bytes),
        },
        "assets": new_assets,
        "stats": stats,
        "preview": preview_obj,
    }
    raw_abilities = exp_item.get("abilities")
    if raw_abilities is None:
        raw_abilities = manifest.get("abilities")
    if raw_abilities is not None:
        if not isinstance(raw_abilities, list):
            raise ValidationError(f'core built-in "{item_id}": abilities must be a list')
        candidate["abilities"] = list(raw_abilities)
    if exp_item.get("alert_events") is not None:
        if not isinstance(exp_item["alert_events"], list):
            raise ValidationError(f'core built-in "{item_id}": alert_events must be a list')
        if exp_item["alert_events"]:
            candidate["alert_events"] = list(exp_item["alert_events"])
    if exp_item.get("min_app_version") is not None:
        candidate["min_app_version"] = exp_item["min_app_version"]

    if existing is not None:
        norm_old = {k: v for k, v in existing.items() if k not in ("created_at", "updated_at")}
        norm_new = {k: v for k, v in candidate.items() if k not in ("created_at", "updated_at")}
        if norm_old == norm_new and _is_int(existing.get("updated_at")) and existing["updated_at"] > 0:
            candidate["updated_at"] = existing["updated_at"]
            return candidate, "unchanged"
        return candidate, "updated"
    return candidate, "added"


def cmd_sync_builtins(args: argparse.Namespace) -> None:
    """Imports core `.ferrodesign` packs and catalog metadata from the web exporter's output dir."""
    store_dir = args.repo
    export_dir = os.path.abspath(args.export_dir)
    if not os.path.isdir(export_dir):
        raise ValidationError(f"export directory not found: {args.export_dir}")

    key_path = _absolute_key_path(args.key)
    _preflight_signing_key(key_path, args.no_sign)
    _, cat = _load_catalog(store_dir)
    validate_catalog(cat, store_dir=store_dir, verify_disk_files=True)

    exp_cat_path = os.path.join(export_dir, CATALOG_FILENAME)
    if not os.path.isfile(exp_cat_path):
        raise ValidationError(f"no {CATALOG_FILENAME} found in export directory {args.export_dir}")
    exp_raw = _read_bytes(exp_cat_path, MAX_CATALOG_BYTES, f"export {CATALOG_FILENAME}")
    try:
        exp_cat = loads_strict(exp_raw)
    except (UnicodeDecodeError, json.JSONDecodeError) as err:
        raise ValidationError(f"export {CATALOG_FILENAME} isn't readable UTF-8 JSON: {err}") from err
    if not isinstance(exp_cat, dict) or exp_cat.get("version") != 1:
        raise ValidationError(f"export {CATALOG_FILENAME} must be version 1")
    exp_creators = exp_cat.get("creators")
    exp_items = exp_cat.get("items")
    if not isinstance(exp_creators, list) or not isinstance(exp_items, list) or not exp_items:
        raise ValidationError(f"export {CATALOG_FILENAME} must contain non-empty 'creators' and 'items' arrays")

    next_creators = list(cat["creators"])
    known_creator_ids = {c.get("id") for c in next_creators}
    for c in exp_creators:
        cid = check_creator(c)
        if cid not in known_creator_ids:
            next_creators.append(copy.deepcopy(c))
            known_creator_ids.add(cid)
    if "ferrocast" not in known_creator_ids:
        raise ValidationError("no 'ferrocast' creator found in store or export catalog")

    prev_generated_at = int(cat["generated_at"])
    next_generated_at = _bump_generated_at(prev_generated_at)
    pulled_ids = {str(p.get("id")) for p in cat.get("pulled", []) if isinstance(p, dict)}
    existing_by_id = {str(it.get("id")): it for it in cat["items"]}

    seen_exp_ids: set[str] = set()
    synced_items: list[dict[str, Any]] = []
    pending_writes: list[tuple[str, bytes]] = []
    counts = {"added": 0, "updated": 0, "unchanged": 0, "skipped_pulled": 0}

    for exp_item in exp_items:
        iid = exp_item.get("id") if isinstance(exp_item, dict) else None
        if isinstance(iid, str):
            if iid in seen_exp_ids:
                raise ValidationError(f'export catalog has duplicate item "{iid}"')
            seen_exp_ids.add(iid)
        synced, status = _sync_one_builtin_item(
            exp_item,
            export_dir,
            store_dir,
            existing_by_id.get(str(iid)) if isinstance(iid, str) else None,
            pulled_ids,
            next_generated_at,
            pending_writes,
            args.skip_pulled,
        )
        counts[status] += 1
        if synced is not None:
            synced_items.append(synced)

    kept_existing: list[dict[str, Any]] = []
    pruned_items: list[dict[str, Any]] = []
    replaced_old_items: list[dict[str, Any]] = []
    for it in cat["items"]:
        iid = str(it.get("id"))
        if it.get("core"):
            if iid in seen_exp_ids:
                replaced_old_items.append(it)
            elif not args.prune:
                kept_existing.append(it)
            else:
                pruned_items.append(it)
        else:
            kept_existing.append(it)

    next_items = _sort_items(kept_existing + synced_items)
    next_cat = dict(cat)
    next_cat["generated_at"] = next_generated_at
    next_cat["creators"] = next_creators
    next_cat["items"] = next_items

    validate_catalog(
        next_cat,
        store_dir=store_dir,
        previous_generated_at=prev_generated_at,
        verify_disk_files=False,
    )
    writes = _plan_writes(store_dir, kept_existing, pending_writes)
    delete_candidates = _referenced_local_paths(replaced_old_items + pruned_items)
    result = _publish_change(
        store_dir,
        next_cat,
        key_path,
        args.no_sign,
        prev_generated_at,
        writes,
        delete_candidates,
        _referenced_local_paths(next_items),
    )
    print(
        f"synced {len(synced_items)} core item(s) "
        f"(added={counts['added']}, updated={counts['updated']}, unchanged={counts['unchanged']}, "
        f"pruned={len(pruned_items)}, skipped_pulled={counts['skipped_pulled']})"
    )
    if result.signed:
        print(f"signed: {SIGNATURE_FILENAME}")
    _print_git_next_steps(store_dir, f"store: sync {len(synced_items)} core built-ins", result)


def cmd_edit(args: argparse.Namespace) -> None:
    """Edits metadata or preview/media assets of an existing item without replacing its package."""
    store_dir = args.repo
    key_path = _absolute_key_path(args.key)
    _preflight_signing_key(key_path, args.no_sign)
    _, cat = _load_catalog(store_dir)
    validate_catalog(cat, store_dir=store_dir, verify_disk_files=True)

    if not good_store_id(args.id):
        raise ValidationError(f'item id "{args.id}": invalid format')
    target = next((it for it in cat["items"] if it.get("id") == args.id), None)
    if target is None:
        raise ValidationError(f'item "{args.id}" not found in {CATALOG_FILENAME}')

    has_change = any(
        [
            args.title is not None,
            args.summary is not None,
            args.tags is not None,
            args.clear_tags,
            args.license is not None,
            args.featured is not None,
            args.sandboxed is not None,
            args.min_app_version is not None,
            args.clear_min_app_version,
            args.schema_version is not None,
            args.abilities is not None,
            args.clear_abilities,
            args.palette is not None,
            args.style is not None,
            args.motion is not None,
            args.headline is not None,
            args.clear_headline,
            args.subline is not None,
            args.clear_subline,
            args.scenes_hint is not None,
            args.clear_scenes_hint,
            args.has_alerts is not None,
            args.clear_has_alerts,
            args.preview is not None,
            args.media is not None,
            args.drop_preview_design,
        ]
    )
    if not has_change:
        raise ValidationError("edit needs at least one field to change")
    contradictory = [
        ("--tags", args.tags is not None, "--clear-tags", args.clear_tags),
        ("--min-app-version", args.min_app_version is not None, "--clear-min-app-version", args.clear_min_app_version),
        ("--abilities", args.abilities is not None, "--clear-abilities", args.clear_abilities),
        ("--headline", args.headline is not None, "--clear-headline", args.clear_headline),
        ("--subline", args.subline is not None, "--clear-subline", args.clear_subline),
        ("--scenes-hint", args.scenes_hint is not None, "--clear-scenes-hint", args.clear_scenes_hint),
        ("--has-alerts", args.has_alerts is not None, "--clear-has-alerts", args.clear_has_alerts),
    ]
    for set_flag, has_set, clr_flag, has_clr in contradictory:
        if has_set and has_clr:
            raise ValidationError(f"cannot combine {set_flag} and {clr_flag}")
    if args.drop_preview_design and target.get("core"):
        raise ValidationError(f'cannot drop preview.design on core item "{args.id}"')

    prev_generated_at = int(cat["generated_at"])
    next_generated_at = _bump_generated_at(prev_generated_at)

    updated = copy.deepcopy(target)
    if args.title is not None:
        updated["title"] = args.title
    if args.summary is not None:
        updated["summary"] = args.summary
    if args.clear_tags:
        updated["tags"] = []
    elif args.tags is not None:
        updated["tags"] = _parse_tags(args.tags)
    if args.license is not None:
        updated["license"] = args.license
    if args.featured is not None:
        updated["featured"] = bool(args.featured)
    if args.sandboxed is not None:
        updated["sandboxed"] = bool(args.sandboxed)
    if args.clear_min_app_version:
        updated.pop("min_app_version", None)
    elif args.min_app_version is not None:
        updated["min_app_version"] = args.min_app_version
    if args.schema_version is not None:
        updated["schema_version"] = args.schema_version
    if args.clear_abilities:
        updated.pop("abilities", None)
    elif args.abilities is not None:
        updated["abilities"] = _parse_tags(args.abilities)

    preview_obj = dict(updated.get("preview") or {})
    if args.palette is not None:
        preview_obj["palette"] = list(args.palette)
    if args.style is not None:
        preview_obj["style"] = args.style
    if args.motion is not None:
        preview_obj["motion"] = args.motion
    if args.clear_headline:
        preview_obj.pop("headline", None)
    elif args.headline is not None:
        preview_obj["headline"] = args.headline
    if args.clear_subline:
        preview_obj.pop("subline", None)
    elif args.subline is not None:
        preview_obj["subline"] = args.subline
    if args.clear_scenes_hint:
        preview_obj.pop("scenes_hint", None)
    elif args.scenes_hint is not None:
        preview_obj["scenes_hint"] = args.scenes_hint
    if args.clear_has_alerts:
        preview_obj.pop("has_alerts", None)
    elif args.has_alerts is not None:
        preview_obj["has_alerts"] = bool(args.has_alerts)
    if args.drop_preview_design:
        preview_obj.pop("design", None)
    updated["preview"] = preview_obj

    pending_asset_writes: list[tuple[str, bytes]] = []
    if args.preview is not None or args.media is not None:
        kept_assets = list(target.get("assets", []))
        if args.preview is not None:
            kept_assets = [a for a in kept_assets if a.get("role") != "preview"]
            for p in args.preview:
                entry, rel, raw = _infer_asset_entry(store_dir, args.id, p, "preview")
                kept_assets.append(entry)
                pending_asset_writes.append((rel, raw))
        if args.media is not None:
            kept_assets = [a for a in kept_assets if a.get("role") != "media"]
            for m in args.media:
                entry, rel, raw = _infer_asset_entry(store_dir, args.id, m, "media")
                kept_assets.append(entry)
                pending_asset_writes.append((rel, raw))
        updated["assets"] = kept_assets

    updated["updated_at"] = next_generated_at
    other_items = [it for it in cat["items"] if it.get("id") != args.id]
    next_items = _sort_items(other_items + [updated])
    next_cat = dict(cat)
    next_cat["generated_at"] = next_generated_at
    next_cat["items"] = next_items

    validate_catalog(
        next_cat,
        store_dir=store_dir,
        previous_generated_at=prev_generated_at,
        verify_disk_files=False,
    )
    writes = _plan_writes(store_dir, other_items, pending_asset_writes)
    result = _publish_change(
        store_dir,
        next_cat,
        key_path,
        args.no_sign,
        prev_generated_at,
        writes,
        _referenced_local_paths([target]),
        _referenced_local_paths(next_items),
    )
    print(f"edited {args.id}")
    if result.signed:
        print(f"signed: {SIGNATURE_FILENAME}")
    _print_git_next_steps(store_dir, f"store: edit {args.id}", result)


def cmd_pull(args: argparse.Namespace) -> None:
    """Emergency-pulls an item: deletes it from items/disk and appends a top-level pulled tombstone."""
    store_dir = args.repo
    key_path = _absolute_key_path(args.key)
    _preflight_signing_key(key_path, args.no_sign)
    if not good_store_id(args.id):
        raise ValidationError(f'item id "{args.id}": invalid format')
    if args.id == DEFAULT_ALERT_ID:
        raise ValidationError(f"cannot pull {DEFAULT_ALERT_ID}: it is the built-in default alert")
    reason = check_plain_text("reason", args.reason, 200, False)

    _, cat = _load_catalog(store_dir)
    validate_catalog(cat, store_dir=store_dir, verify_disk_files=True)

    existing_pulled = list(cat.get("pulled", []))
    if any(isinstance(p, dict) and p.get("id") == args.id for p in existing_pulled):
        raise ValidationError(f'item "{args.id}" is already in pulled')

    target = next((it for it in cat["items"] if it.get("id") == args.id), None)
    remaining = [it for it in cat["items"] if it.get("id") != args.id]

    prev_generated_at = int(cat["generated_at"])
    next_generated_at = _bump_generated_at(prev_generated_at)
    existing_pulled.append({"id": args.id, "reason": reason, "pulled_at": next_generated_at})

    next_cat = dict(cat)
    next_cat["generated_at"] = next_generated_at
    next_cat["items"] = remaining
    next_cat["pulled"] = existing_pulled

    validate_catalog(
        next_cat,
        store_dir=store_dir,
        previous_generated_at=prev_generated_at,
        verify_disk_files=False,
    )
    result = _publish_change(
        store_dir,
        next_cat,
        key_path,
        args.no_sign,
        prev_generated_at,
        {},
        _referenced_local_paths([target]) if target is not None else set(),
        _referenced_local_paths(remaining),
    )
    print(f"pulled {args.id} (deleted {len(result.deleted)} file(s): {', '.join(result.deleted) or 'none'})")
    if result.signed:
        print(f"signed: {SIGNATURE_FILENAME}")
    _print_git_next_steps(store_dir, f"store: pull {args.id}", result)


def cmd_undo(args: argparse.Namespace) -> None:
    """Restores a previous git revision's catalog and files, bumping generated_at strictly higher."""
    store_dir = args.repo
    rev = args.rev
    if not isinstance(rev, str) or not rev.strip() or rev.strip().startswith("-"):
        raise ValidationError(f'invalid git revision "{rev}"')
    rev = rev.strip()

    key_path = _absolute_key_path(args.key)
    _preflight_signing_key(key_path, args.no_sign)
    _, current_cat = _load_catalog(store_dir)
    if not isinstance(current_cat, dict):
        current_cat = {}
    current_gen_raw = current_cat.get("generated_at", 0)
    if not _is_int(current_gen_raw) or current_gen_raw < 0:
        raise ValidationError("current generated_at must be a non-negative integer")
    current_gen = int(current_gen_raw)

    proc = subprocess.run(
        ["git", "-C", store_dir, "rev-parse", "--verify", f"{rev}^{{commit}}"],
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        raise ValidationError(f'git revision "{rev}" not found in {store_dir}')
    commit = proc.stdout.strip()

    prev_raw = _git_show_bounded(store_dir, commit, CATALOG_FILENAME, MAX_CATALOG_BYTES, CATALOG_FILENAME)
    try:
        prev_cat = loads_strict(prev_raw)
    except (UnicodeDecodeError, json.JSONDecodeError) as err:
        raise ValidationError(f"{CATALOG_FILENAME} at {rev} isn't readable UTF-8 JSON: {err}") from err
    validate_catalog(prev_cat, store_dir=store_dir, verify_disk_files=False)

    writes: dict[str, bytes] = {}
    for item in prev_cat["items"]:
        pkg = item["package"]
        pkg_url = pkg["url"]
        if is_relative_catalog_path(pkg_url):
            dest = _resolve_inside(store_dir, pkg_url, "package.url")
            need = True
            if os.path.isfile(dest):
                try:
                    existing_bytes = _read_bytes(dest, max_package_size_for_format(pkg["format"]), pkg_url)
                    need = len(existing_bytes) != pkg["size"] or sha256_bytes(existing_bytes) != pkg["sha256"]
                except ValidationError:
                    need = True
            if need:
                data = _git_show_bounded(
                    store_dir,
                    commit,
                    pkg_url,
                    max_package_size_for_format(pkg["format"]),
                    f'package "{pkg_url}"',
                )
                if len(data) != pkg["size"] or sha256_bytes(data) != pkg["sha256"]:
                    raise ValidationError(f'restored package "{pkg_url}" at {rev} fails size/sha256 check')
                writes[pkg_url] = data

        for asset in item.get("assets", []):
            aurl = asset["url"]
            if is_relative_catalog_path(aurl):
                dest = _resolve_inside(store_dir, aurl, "asset.url")
                need = True
                if os.path.isfile(dest):
                    try:
                        existing_bytes = _read_bytes(dest, MAX_ASSET_BYTES, aurl)
                        need = len(existing_bytes) != asset["size"] or sha256_bytes(existing_bytes) != asset["sha256"]
                    except ValidationError:
                        need = True
                if need:
                    data = _git_show_bounded(store_dir, commit, aurl, MAX_ASSET_BYTES, f'asset "{aurl}"')
                    if len(data) != asset["size"] or sha256_bytes(data) != asset["sha256"]:
                        raise ValidationError(f'restored asset "{aurl}" at {rev} fails size/sha256 check')
                    writes[aurl] = data

    prev_floor = max(current_gen, int(prev_cat["generated_at"]))
    next_generated_at = _bump_generated_at(prev_floor)
    next_cat = dict(prev_cat)
    next_cat["generated_at"] = next_generated_at

    validate_catalog(
        next_cat,
        store_dir=store_dir,
        previous_generated_at=prev_floor + 1,
        verify_disk_files=False,
    )
    delete_candidates = _referenced_local_paths(current_cat.get("items", []))
    result = _publish_change(
        store_dir,
        next_cat,
        key_path,
        args.no_sign,
        prev_floor + 1,
        writes,
        delete_candidates,
        _referenced_local_paths(next_cat["items"]),
    )
    short_sha = commit[:8]
    print(
        f"undid catalog to {rev} ({short_sha}) with generated_at={next_generated_at} "
        f"(restored {len(writes)} file(s), deleted {len(result.deleted)} file(s))"
    )
    if result.signed:
        print(f"signed: {SIGNATURE_FILENAME}")
    _print_git_next_steps(store_dir, f"store: undo to {short_sha}", result)


def cmd_preview(args: argparse.Namespace) -> None:
    """Validates catalog and prints (or starts) local FERROCAST_STORE_URL instructions for dev builds."""
    store_dir = args.repo
    if not (1 <= args.port <= 65535):
        raise ValidationError(f"port {args.port}: must be 1..=65535")

    _, cat = _load_catalog(store_dir)
    validate_catalog(cat, store_dir=store_dir, verify_disk_files=True)
    warn_if_catalog_large(os.path.getsize(os.path.join(store_dir, CATALOG_FILENAME)))

    sig_path = os.path.join(store_dir, SIGNATURE_FILENAME)
    if not os.path.isfile(sig_path):
        print(
            f"WARNING: {SIGNATURE_FILENAME} is missing; debug Ferrocast builds require a valid signature.",
            file=sys.stderr,
        )

    url = f"http://127.0.0.1:{args.port}/{CATALOG_FILENAME}"
    print("Local store server (127.0.0.1 only, debug builds verify signature against pinned key):")
    print(f"  python3 -m http.server {args.port} --bind 127.0.0.1 --directory {shlex.quote(os.path.abspath(store_dir))}")
    print("\nPoint a dev Ferrocast app at this local catalog:")
    print(f"  FERROCAST_STORE_URL={url}")

    if args.serve:
        handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=os.path.abspath(store_dir))
        server = http.server.ThreadingHTTPServer(("127.0.0.1", args.port), handler)
        print(f"\nServing {store_dir} on {url} (Ctrl+C to stop)...")
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            pass
        finally:
            server.server_close()


def cmd_list(args: argparse.Namespace) -> None:
    _, cat = _load_catalog(args.repo)
    validate_catalog(cat, store_dir=args.repo, verify_disk_files=True)
    warn_if_catalog_large(os.path.getsize(os.path.join(args.repo, CATALOG_FILENAME)))
    creators = cat["creators"]
    items = cat["items"]
    pulled = cat.get("pulled", [])
    print(f"Store catalog v{cat['version']} (generated_at={cat['generated_at']})")
    print(f"Creators ({len(creators)}): {', '.join(c['id'] for c in creators) or '(none)'}")
    print(f"Items ({len(items)}):")
    for it in items:
        flags = []
        if it.get("core"):
            flags.append("core")
        if it.get("featured"):
            flags.append("featured")
        if it.get("sandboxed"):
            flags.append("sandboxed")
        if it.get("min_app_version"):
            flags.append(f"min_app>={it['min_app_version']}")
        flag_str = f" [{', '.join(flags)}]" if flags else ""
        tags_str = f" tags={','.join(it.get('tags', []))}" if it.get("tags") else ""
        print(
            f"  - {it['id']} v{it['version']} ({it['kind']}/{it['package']['format']}, "
            f"{it['package']['size']} B, creator={it['creator_id']}){flag_str}{tags_str}: {it['title']}"
        )
    if pulled:
        print(f"Pulled ({len(pulled)}):")
        for entry in pulled:
            pat = entry.get("pulled_at")
            pat_str = f"pulled_at={pat}" if pat is not None else "pulled_at=?"
            reason_str = entry.get("reason") or "(no reason)"
            print(f"  - {entry['id']} ({pat_str}): {reason_str}")


def cmd_add(args: argparse.Namespace) -> None:
    store_dir = args.repo
    key_path = _absolute_key_path(args.key)
    _preflight_signing_key(key_path, args.no_sign)
    _, cat = _load_catalog(store_dir)
    validate_catalog(cat, store_dir=store_dir, verify_disk_files=True)

    pack_path = args.pack
    if not os.path.isfile(pack_path):
        raise ValidationError(f"pack file not found: {pack_path}")
    ext = os.path.splitext(pack_path)[1].lower()
    if ext not in (".ferrodesign", ".ferroalert"):
        raise ValidationError(f'unsupported pack extension "{ext}" (expected .ferrodesign or .ferroalert)')

    pkg_format = "ferrodesign" if ext == ".ferrodesign" else "ferroalert"
    pack_bytes = _read_bytes(pack_path, max_package_size_for_format(pkg_format), f'pack "{pack_path}"')

    inferred_design: dict[str, Any] | None = None
    inferred_alert_events: list[str] = []
    inferred_layers_hint: int | None = None
    inferred_scenes_hint: int | None = None
    inferred_has_alerts: bool | None = None
    inferred_schema_version = 1
    inferred_style = "minimal"
    inferred_motion = "smooth"
    inferred_kind = args.kind

    if pkg_format == "ferrodesign":
        manifest, designs = inspect_design_archive(pack_bytes)
        inferred_schema_version = max(int(d["schema"]) for d in designs)
        if manifest.get("schema_version") is not None:
            inferred_schema_version = max(inferred_schema_version, int(manifest["schema_version"]))
        m_kind = manifest.get("kind")
        if inferred_kind is None:
            if m_kind == "scene":
                inferred_kind = "overlay"
            elif m_kind in ("theme", "alert", "widget", "overlay"):
                inferred_kind = m_kind
            else:
                raise ValidationError(
                    f"could not determine item kind from .ferrodesign manifest kind={m_kind!r}; pass --kind"
                )
        first_design = designs[0]
        tags_obj = first_design.get("tags") or {}
        if tags_obj.get("style") in STYLE_TAGS:
            inferred_style = tags_obj["style"]
        if tags_obj.get("motion") in MOTION_TAGS:
            inferred_motion = tags_obj["motion"]
        inferred_design = first_design
        if first_design.get("kind") == "alert":
            inferred_layers_hint = len((first_design.get("content") or {}).get("variations") or []) or None
        elif first_design.get("kind") == "theme":
            content = first_design.get("content") or {}
            scenes = content.get("scenes") or []
            inferred_layers_hint = sum(len(s.get("layers") or []) for s in scenes if isinstance(s, dict)) or None
            inferred_scenes_hint = len(scenes) or None
            inferred_has_alerts = bool(content.get("alert_design")) or any(
                d.get("kind") == "alert" for d in designs
            )
        elif first_design.get("kind") == "scene":
            inferred_layers_hint = len((first_design.get("content") or {}).get("layers") or []) or None
        elif first_design.get("kind") == "widget":
            inferred_layers_hint = 1
    else:
        bundle = inspect_alert_bundle(pack_bytes)
        if inferred_kind is None:
            inferred_kind = "alert"
        elif inferred_kind != "alert":
            raise ValidationError(f'kind "{inferred_kind}" cannot use package format "ferroalert"')
        inferred_alert_events = list(bundle["events"])
        inferred_layers_hint = len(bundle["variations"])

    if not good_store_id(args.id):
        raise ValidationError(f'item id "{args.id}": invalid format (3-80 lowercase letters, digits, ., _, -)')

    if any(p.get("id") == args.id for p in cat.get("pulled", [])):
        raise ValidationError(f'item "{args.id}" is in pulled; cannot add a pulled item')

    existing = next((it for it in cat["items"] if it.get("id") == args.id), None)
    if existing and existing.get("core"):
        raise ValidationError(f'item "{args.id}" is a core item; use sync-builtins or edit instead')
    if args.id.startswith("builtin."):
        raise ValidationError(f'item id "{args.id}": builtin.* is reserved for core items; use sync-builtins instead')

    title = args.title if args.title is not None else (existing.get("title") if existing else None)
    summary = args.summary if args.summary is not None else (existing.get("summary") if existing else None)
    version = args.version if args.version is not None else (existing.get("version") if existing else None)
    if title is None:
        raise ValidationError("--title is required when adding a new pack")
    if summary is None:
        raise ValidationError("--summary is required when adding a new pack")
    if version is None:
        raise ValidationError("--version is required when adding a new pack")

    creator_id = args.creator
    if creator_id is None:
        if existing is not None:
            creator_id = existing["creator_id"]
        elif any(c.get("id") == "ferrocast" for c in cat["creators"]):
            creator_id = "ferrocast"
        else:
            raise ValidationError("--creator is required (no default 'ferrocast' creator in catalog)")

    license_str = (
        args.license if args.license is not None else (existing.get("license") if existing else "CC-BY-4.0")
    )
    tags = _parse_tags(args.tags) if args.tags is not None else list(existing.get("tags", [])) if existing else []
    featured = (
        args.featured
        if args.featured is not None
        else (bool(existing.get("featured", False)) if existing else False)
    )
    if args.sandboxed is not None:
        sandboxed = bool(args.sandboxed)
    elif existing is not None and pkg_format == existing.get("package", {}).get("format"):
        sandboxed = bool(existing.get("sandboxed", False))
    else:
        sandboxed = pkg_format == "ferroalert"

    min_app_version = (
        args.min_app_version
        if args.min_app_version is not None
        else (existing.get("min_app_version") if existing else None)
    )

    prev_generated_at = int(cat["generated_at"])
    next_generated_at = _bump_generated_at(prev_generated_at)
    created_at = int(existing.get("created_at", next_generated_at)) if existing else next_generated_at

    pkg_rel_url = _package_rel_url(args.id, str(version), pkg_format)
    if not is_relative_catalog_path(pkg_rel_url):
        raise ValidationError(f'package path "{pkg_rel_url}" contains disallowed characters')
    _resolve_inside(store_dir, pkg_rel_url, "package.url")

    new_assets: list[dict[str, Any]] = []
    pending_asset_writes: list[tuple[str, bytes]] = []
    if args.preview is not None or args.media is not None:
        for p in args.preview or []:
            entry, rel, raw = _infer_asset_entry(store_dir, args.id, p, "preview")
            new_assets.append(entry)
            pending_asset_writes.append((rel, raw))
        for m in args.media or []:
            entry, rel, raw = _infer_asset_entry(store_dir, args.id, m, "media")
            new_assets.append(entry)
            pending_asset_writes.append((rel, raw))
    elif existing is not None:
        new_assets = list(existing.get("assets", []))

    existing_preview = (existing.get("preview") or {}) if existing else {}
    palette = (
        list(args.palette)
        if args.palette is not None
        else (list(existing_preview.get("palette")) if existing_preview.get("palette") else ["#101216", "#33d4ff", "#ffa424"])
    )
    style = args.style if args.style is not None else existing_preview.get("style", inferred_style)
    motion = args.motion if args.motion is not None else existing_preview.get("motion", inferred_motion)
    headline = args.headline if args.headline is not None else existing_preview.get("headline", title)
    subline = args.subline if args.subline is not None else existing_preview.get("subline", summary[:120])

    preview_obj: dict[str, Any] = {
        "palette": palette,
        "style": style,
        "motion": motion,
    }
    if headline is not None:
        preview_obj["headline"] = headline
    if subline is not None:
        preview_obj["subline"] = subline
    layers_hint = existing_preview.get("layers_hint") if inferred_layers_hint is None else inferred_layers_hint
    if layers_hint is not None:
        preview_obj["layers_hint"] = layers_hint
    scenes_hint = (
        args.scenes_hint
        if args.scenes_hint is not None
        else (inferred_scenes_hint if inferred_scenes_hint is not None else existing_preview.get("scenes_hint"))
    )
    if scenes_hint is not None:
        preview_obj["scenes_hint"] = scenes_hint
    has_alerts = (
        args.has_alerts
        if args.has_alerts is not None
        else (inferred_has_alerts if inferred_has_alerts is not None else existing_preview.get("has_alerts"))
    )
    if has_alerts is not None:
        preview_obj["has_alerts"] = has_alerts
    if inferred_design is not None:
        preview_obj["design"] = inferred_design
    elif pkg_format == "ferrodesign" and existing_preview.get("design") is not None:
        preview_obj["design"] = existing_preview["design"]

    stats = (
        dict(existing.get("stats"))
        if existing and isinstance(existing.get("stats"), dict)
        else {"installs": 0, "rating_avg": 0.0, "rating_count": 0}
    )

    schema_version = (
        args.schema_version
        if args.schema_version is not None
        else (inferred_schema_version if pkg_format == "ferrodesign" else existing.get("schema_version") if existing else None)
    )
    abilities = (
        _parse_tags(args.abilities)
        if args.abilities is not None
        else (
            list(manifest["abilities"])
            if pkg_format == "ferrodesign" and manifest.get("abilities") is not None
            else (list(existing.get("abilities", [])) if existing and "abilities" in existing else None)
        )
    )

    new_item: dict[str, Any] = {
        "id": args.id,
        "kind": inferred_kind,
        "title": title,
        "summary": summary,
        "version": version,
        "creator_id": creator_id,
        "tags": tags,
        "license": license_str,
        "sandboxed": sandboxed,
        "featured": featured,
        "created_at": created_at,
        "updated_at": next_generated_at,
        "package": {
            "format": pkg_format,
            "url": pkg_rel_url,
            "sha256": sha256_bytes(pack_bytes),
            "size": len(pack_bytes),
        },
        "assets": new_assets,
        "stats": stats,
        "preview": preview_obj,
    }
    if schema_version is not None:
        new_item["schema_version"] = schema_version
    if abilities is not None:
        new_item["abilities"] = abilities
    if inferred_alert_events:
        new_item["alert_events"] = inferred_alert_events
    elif inferred_kind == "alert" and existing and existing.get("alert_events"):
        new_item["alert_events"] = existing["alert_events"]
    if min_app_version is not None:
        new_item["min_app_version"] = min_app_version

    next_cat = dict(cat)
    next_cat["generated_at"] = next_generated_at
    next_items = _sort_items([it for it in cat["items"] if it.get("id") != args.id] + [new_item])
    next_cat["items"] = next_items

    # Everything is checked in memory first: nothing is written until it all passes.
    validate_catalog(
        next_cat,
        store_dir=store_dir,
        previous_generated_at=prev_generated_at,
        verify_disk_files=False,
    )
    # Where each file would go, checked against every other item and against each other.
    other_items = [it for it in cat["items"] if it.get("id") != args.id]
    writes = _plan_writes(store_dir, other_items, [(pkg_rel_url, pack_bytes), *pending_asset_writes])

    # Old files of an updated item go once the new catalog is safely in place.
    old_refs = _referenced_local_paths([existing]) if existing is not None else set()
    result = _publish_change(
        store_dir,
        next_cat,
        key_path,
        args.no_sign,
        prev_generated_at,
        writes,
        old_refs,
        _referenced_local_paths(next_items),
    )
    action = "update" if existing else "add"
    print(f"{'updated' if existing else 'added'} {args.id} v{version}: {pkg_rel_url} ({len(pack_bytes)} bytes)")
    if result.signed:
        print(f"signed: {SIGNATURE_FILENAME}")
    _print_git_next_steps(store_dir, f"store: {action} {args.id} {version}", result)


def cmd_remove(args: argparse.Namespace) -> None:
    store_dir = args.repo
    key_path = _absolute_key_path(args.key)
    _preflight_signing_key(key_path, args.no_sign)
    _, cat = _load_catalog(store_dir)
    validate_catalog(cat, store_dir=store_dir, verify_disk_files=True)

    if not good_store_id(args.id):
        raise ValidationError(f'item id "{args.id}": invalid format')

    target = next((it for it in cat["items"] if it.get("id") == args.id), None)
    if target is None:
        raise ValidationError(f'item "{args.id}" not found in {CATALOG_FILENAME}')

    prev_generated_at = int(cat["generated_at"])
    next_generated_at = _bump_generated_at(prev_generated_at)
    remaining = [it for it in cat["items"] if it.get("id") != args.id]

    next_cat = dict(cat)
    next_cat["generated_at"] = next_generated_at
    next_cat["items"] = remaining

    validate_catalog(
        next_cat,
        store_dir=store_dir,
        previous_generated_at=prev_generated_at,
        verify_disk_files=False,
    )

    result = _publish_change(
        store_dir,
        next_cat,
        key_path,
        args.no_sign,
        prev_generated_at,
        {},
        _referenced_local_paths([target]),
        _referenced_local_paths(remaining),
    )
    print(f"removed {args.id} (deleted {len(result.deleted)} file(s): {', '.join(result.deleted) or 'none'})")
    if result.signed:
        print(f"signed: {SIGNATURE_FILENAME}")
    _print_git_next_steps(store_dir, f"store: remove {args.id}", result)


def cmd_curate(args: argparse.Namespace) -> None:
    """Features packs (they sort first) and drops named preview pictures, in one signed change.

    `--feature ID` marks a pack featured: featured packs list first, then the rest by title.
    `--drop-asset ID:NAME` removes one asset from a pack and deletes its file. Nothing else in the
    catalog or the packages changes. Every name is checked before anything is written.
    """
    store_dir = args.repo
    key_path = _absolute_key_path(args.key)
    _preflight_signing_key(key_path, args.no_sign)
    features: list[str] = list(args.feature or [])
    drops: list[str] = list(args.drop_asset or [])
    if not features and not drops:
        raise ValidationError("curate needs --feature ID and/or --drop-asset ID:NAME")
    _, cat = _load_catalog(store_dir)
    validate_catalog(cat, store_dir=store_dir, verify_disk_files=True)
    by_id = {it.get("id"): it for it in cat["items"]}
    for item_id in features:
        if item_id not in by_id:
            raise ValidationError(f'--feature "{item_id}": no such pack in {CATALOG_FILENAME}')
    drop_names: dict[str, set[str]] = {}
    for spec in drops:
        item_id, sep, name = spec.partition(":")
        if not sep or not item_id or not name:
            raise ValidationError(f'--drop-asset "{spec}": write it as ID:NAME (for example pack-id:landscape-in_game.webp)')
        item = by_id.get(item_id)
        if item is None:
            raise ValidationError(f'--drop-asset "{spec}": no such pack "{item_id}"')
        if not any(a.get("name") == name for a in item.get("assets", [])):
            raise ValidationError(f'--drop-asset "{spec}": pack "{item_id}" has no asset named "{name}"')
        drop_names.setdefault(item_id, set()).add(name)

    prev_generated_at = int(cat["generated_at"])
    next_generated_at = _bump_generated_at(prev_generated_at)
    dropped_items: list[dict[str, Any]] = []
    next_items: list[dict[str, Any]] = []
    for it in cat["items"]:
        nxt = dict(it)
        if it.get("id") in features:
            nxt["featured"] = True
        gone = drop_names.get(str(it.get("id")), set())
        if gone:
            nxt["assets"] = [a for a in it.get("assets", []) if a.get("name") not in gone]
            dropped_items.append({"assets": [a for a in it.get("assets", []) if a.get("name") in gone]})
        next_items.append(nxt)
    next_items = _sort_items(next_items)
    next_cat = dict(cat)
    next_cat["generated_at"] = next_generated_at
    next_cat["items"] = next_items
    validate_catalog(
        next_cat,
        store_dir=store_dir,
        previous_generated_at=prev_generated_at,
        verify_disk_files=False,
    )
    result = _publish_change(
        store_dir,
        next_cat,
        key_path,
        args.no_sign,
        prev_generated_at,
        {},
        _referenced_local_paths(dropped_items),
        _referenced_local_paths(next_items),
    )
    for item_id in features:
        print(f"featured {item_id}")
    for spec in drops:
        print(f"dropped {spec}")
    print(f"deleted {len(result.deleted)} file(s): {', '.join(result.deleted) or 'none'}")
    if result.signed:
        print(f"signed: {SIGNATURE_FILENAME}")
    _print_git_next_steps(store_dir, "store: curate previews and order", result)


def cmd_sign(args: argparse.Namespace) -> None:
    """Signs the catalog as it is on disk (after an `add` or `remove` with --no-sign)."""
    store_dir = args.repo
    if args.no_sign:
        raise ValidationError("sign needs a key: leave out --no-sign")
    key_path = _absolute_key_path(args.key)
    _preflight_signing_key(key_path, False)
    # One read: the bytes that are validated are the bytes that are staged and signed.
    path = os.path.join(store_dir, CATALOG_FILENAME)
    if not os.path.isfile(path):
        raise ValidationError(f"no {CATALOG_FILENAME} found in {store_dir}")
    raw = _read_bytes(path, MAX_CATALOG_BYTES, CATALOG_FILENAME)
    try:
        cat = loads_strict(raw)
    except (UnicodeDecodeError, json.JSONDecodeError) as err:
        raise ValidationError(f"{CATALOG_FILENAME} isn't readable UTF-8 JSON: {err}") from err
    validate_catalog(cat, store_dir=store_dir, verify_disk_files=True)
    warn_if_catalog_large(len(raw))
    staging = tempfile.mkdtemp(prefix=".store-add-", dir=store_dir)
    try:
        with open(os.path.join(staging, CATALOG_FILENAME), "wb") as f:
            f.write(raw)
        sig_bytes = _sign_staged_catalog(staging, key_path)
    finally:
        shutil.rmtree(staging, ignore_errors=True)
    # The catalog must not have changed while signing: a signature for other bytes is worse than none.
    if _read_bytes(path, MAX_CATALOG_BYTES, CATALOG_FILENAME) != raw:
        raise ValidationError(f"{CATALOG_FILENAME} changed while it was being signed; run sign again")
    _atomic_write(os.path.join(store_dir, SIGNATURE_FILENAME), sig_bytes)
    print(f"signed: {SIGNATURE_FILENAME}")
    git = ["git", "-C", store_dir]
    print("\nNext steps (never pushed automatically; review and run manually):")
    print("  commit the files of the earlier add or remove together with the signature:")
    print(f"  {shlex.join(git + ['add', '--', SIGNATURE_FILENAME])}")


def cmd_verify(args: argparse.Namespace) -> None:
    """Verifies store-catalog.json, disk files, schema/size bounds, and minisign signature."""
    store_dir = args.repo
    cat_path = os.path.join(store_dir, CATALOG_FILENAME)
    if not os.path.isfile(cat_path):
        raise ValidationError(f"no {CATALOG_FILENAME} found in {store_dir}")
    raw = _read_bytes(cat_path, MAX_CATALOG_BYTES, CATALOG_FILENAME)
    try:
        cat = loads_strict(raw)
    except (UnicodeDecodeError, json.JSONDecodeError) as err:
        raise ValidationError(f"{CATALOG_FILENAME} isn't readable UTF-8 JSON: {err}") from err
    validate_catalog(cat, store_dir=store_dir, verify_disk_files=True)
    warn_if_catalog_large(len(raw))

    sig_info = "unsigned (--no-sig)"
    if not args.no_sig:
        sig_path = os.path.join(store_dir, SIGNATURE_FILENAME)
        if not os.path.isfile(sig_path):
            raise ValidationError(f"no {SIGNATURE_FILENAME} found in {store_dir}")
        try:
            sig_text = _read_bytes(sig_path, MAX_SIG_BYTES, SIGNATURE_FILENAME).decode("utf-8", errors="strict")
        except UnicodeDecodeError as err:
            raise ValidationError(f"{SIGNATURE_FILENAME} isn't readable UTF-8: {err}") from err
        raw_keys = [_load_pubkey_arg(k) for k in args.pubkey] if args.pubkey else list(DEFAULT_PUBLIC_KEYS)
        ts, _, key_hash = verify_store_signature(
            raw,
            sig_text,
            raw_keys,
            revoked_hashes=cat.get("revoked_key_hashes"),
        )
        sig_info = f"signed ts={ts} key={key_hash[:12]}"

    items = cat["items"]
    core_count = sum(1 for it in items if it.get("core"))
    pulled_count = len(cat.get("pulled", []))
    print(
        f"verified {CATALOG_FILENAME} ({len(raw)} bytes, {len(items)} items "
        f"[{core_count} core], {pulled_count} pulled, {sig_info})"
    )


def _add_common_flags(parser: argparse.ArgumentParser, use_suppress: bool = False) -> None:
    d_repo = argparse.SUPPRESS if use_suppress else DEFAULT_STORE_DIR
    d_key = argparse.SUPPRESS if use_suppress else DEFAULT_KEY_PATH
    d_nosign = argparse.SUPPRESS if use_suppress else False
    parser.add_argument(
        "--repo",
        default=d_repo,
        help=f"path to ferrocast-store clone (default: {DEFAULT_STORE_DIR})",
    )
    parser.add_argument(
        "--key",
        default=d_key,
        help=f"signing key path (default: {DEFAULT_KEY_PATH})",
    )
    parser.add_argument(
        "--no-sign",
        action="store_true",
        default=d_nosign,
        help="validate and write store-catalog.json without running cargo tauri signer",
    )


def build_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(
        description="Manage and sign Ferrocast Theme Store packages (store-catalog.json).",
    )
    _add_common_flags(ap, use_suppress=False)
    sub = ap.add_subparsers(dest="command", required=True)

    p_add = sub.add_parser("add", help="Add or update a pack in store-catalog.json")
    _add_common_flags(p_add, use_suppress=True)
    p_add.add_argument("pack", help="Path to .ferrodesign or .ferroalert file")
    p_add.add_argument("--id", required=True, help="Pack slug id (3-80 chars: a-z0-9._-)")
    p_add.add_argument("--title", help="Display title (1-60 chars; required on add)")
    p_add.add_argument("--summary", help="Short summary (1-200 chars; required on add)")
    p_add.add_argument("--version", help="Pack version (e.g. 1.0.0; required on add)")
    p_add.add_argument("--kind", choices=("theme", "alert", "widget", "overlay"), help="Item category")
    p_add.add_argument("--creator", help="Creator id in store-catalog.json (defaults to existing or 'ferrocast')")
    p_add.add_argument("--license", dest="license", help="SPDX / short license (default CC-BY-4.0)")
    p_add.add_argument("--tags", nargs="*", help="Up to 8 lowercase tags (space or comma separated)")
    p_add.add_argument("--preview", nargs="*", help="Preview image path(s) to copy into assets/")
    p_add.add_argument("--media", nargs="*", help="Companion media asset path(s) to copy into assets/")
    p_add.add_argument("--palette", nargs=3, metavar=("BG", "ARC", "ACCENT"), help="3 hex/transparent preview colours")
    p_add.add_argument("--style", choices=STYLE_TAGS, help="Preview style tag")
    p_add.add_argument("--motion", choices=MOTION_TAGS, help="Preview motion tag")
    p_add.add_argument("--headline", help="Optional preview card headline (<=80 chars)")
    p_add.add_argument("--subline", help="Optional preview card subline (<=120 chars)")
    p_add.add_argument("--featured", action=argparse.BooleanOptionalAction, default=None, help="Mark item featured")
    p_add.add_argument(
        "--sandboxed",
        action=argparse.BooleanOptionalAction,
        default=None,
        help="Mark item sandboxed (defaults true for .ferroalert)",
    )
    p_add.add_argument("--min-app-version", help="Minimum compatible Ferrocast version (e.g. 4.0.0)")
    p_add.add_argument("--schema-version", type=int, help="Minimum design schema_version (1..5)")
    p_add.add_argument("--abilities", nargs="*", help="Up to 16 required ability slugs")
    p_add.add_argument("--scenes-hint", type=int, help="Number of scenes for theme preview badge")
    p_add.add_argument("--has-alerts", action=argparse.BooleanOptionalAction, default=None, help="Theme preview badge has alerts")

    p_rm = sub.add_parser("remove", help="Remove a pack by id and delete its local files")
    _add_common_flags(p_rm, use_suppress=True)
    p_rm.add_argument("id", help="Pack id to remove")

    p_sb = sub.add_parser("sync-builtins", help="Sync core built-in packs from web exporter directory")
    _add_common_flags(p_sb, use_suppress=True)
    p_sb.add_argument("export_dir", help="Output folder from web export-builtins script")
    p_sb.add_argument(
        "--prune",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Remove core items no longer present in export_dir (default: true)",
    )
    p_sb.add_argument(
        "--skip-pulled",
        action="store_true",
        help="Skip any exported id present in catalog.pulled instead of failing",
    )

    p_ed = sub.add_parser("edit", help="Edit an existing item's metadata or previews without replacing its package")
    _add_common_flags(p_ed, use_suppress=True)
    p_ed.add_argument("id", help="Item id to edit")
    p_ed.add_argument("--title", help="Display title (1-60 chars)")
    p_ed.add_argument("--summary", help="Short summary (1-200 chars)")
    p_ed.add_argument("--tags", nargs="*", help="Up to 8 lowercase tags (space or comma separated)")
    p_ed.add_argument("--clear-tags", action="store_true", help="Clear item tags")
    p_ed.add_argument("--license", dest="license", help="SPDX / short license")
    p_ed.add_argument("--featured", action=argparse.BooleanOptionalAction, default=None, help="Mark item featured")
    p_ed.add_argument("--sandboxed", action=argparse.BooleanOptionalAction, default=None, help="Mark item sandboxed")
    p_ed.add_argument("--min-app-version", help="Minimum compatible Ferrocast version")
    p_ed.add_argument("--clear-min-app-version", action="store_true", help="Remove min_app_version")
    p_ed.add_argument("--schema-version", type=int, help="Minimum design schema_version (1..5)")
    p_ed.add_argument("--abilities", nargs="*", help="Up to 16 required ability slugs")
    p_ed.add_argument("--clear-abilities", action="store_true", help="Remove abilities list")
    p_ed.add_argument("--palette", nargs=3, metavar=("BG", "ARC", "ACCENT"), help="3 hex/transparent preview colours")
    p_ed.add_argument("--style", choices=STYLE_TAGS, help="Preview style tag")
    p_ed.add_argument("--motion", choices=MOTION_TAGS, help="Preview motion tag")
    p_ed.add_argument("--headline", help="Preview card headline (<=80 chars)")
    p_ed.add_argument("--clear-headline", action="store_true", help="Remove preview headline")
    p_ed.add_argument("--subline", help="Preview card subline (<=120 chars)")
    p_ed.add_argument("--clear-subline", action="store_true", help="Remove preview subline")
    p_ed.add_argument("--scenes-hint", type=int, help="Number of scenes for theme preview badge")
    p_ed.add_argument("--clear-scenes-hint", action="store_true", help="Remove preview scenes_hint")
    p_ed.add_argument("--has-alerts", action=argparse.BooleanOptionalAction, default=None, help="Theme preview badge has alerts")
    p_ed.add_argument("--clear-has-alerts", action="store_true", help="Remove preview has_alerts")
    p_ed.add_argument("--preview", nargs="*", help="Replace preview image assets")
    p_ed.add_argument("--media", nargs="*", help="Replace companion media assets")
    p_ed.add_argument(
        "--drop-preview-design",
        action="store_true",
        help="Remove redundant preview.design on non-core items",
    )

    p_pl = sub.add_parser("pull", help="Emergency-pull an item (remove files + add top-level pulled tombstone)")
    _add_common_flags(p_pl, use_suppress=True)
    p_pl.add_argument("id", help="Item id to pull")
    p_pl.add_argument("--reason", required=True, help="Short reason why the item was pulled (1-200 chars)")

    p_un = sub.add_parser("undo", help="Re-publish a previous git catalog commit with higher generated_at")
    _add_common_flags(p_un, use_suppress=True)
    p_un.add_argument("--rev", default="HEAD~1", help="Git revision to restore (default: HEAD~1)")

    p_pv = sub.add_parser("preview", help="Validate catalog and print local FERROCAST_STORE_URL preview command")
    p_pv.add_argument(
        "--repo",
        default=argparse.SUPPRESS,
        help=f"path to ferrocast-store clone (default: {DEFAULT_STORE_DIR})",
    )
    p_pv.add_argument("--port", type=int, default=8765, help="Local HTTP port (default: 8765)")
    p_pv.add_argument("--serve", action="store_true", help="Start local 127.0.0.1 HTTP server until Ctrl+C")

    p_cu = sub.add_parser("curate", help="Feature packs (list them first) and drop named preview pictures")
    _add_common_flags(p_cu, use_suppress=True)
    p_cu.add_argument("--feature", action="append", metavar="ID", help="Mark this pack featured (repeatable)")
    p_cu.add_argument(
        "--drop-asset", action="append", metavar="ID:NAME", help="Remove one asset and delete its file (repeatable)"
    )

    p_sg = sub.add_parser("sign", help="Sign store-catalog.json as it is (after add or remove with --no-sign)")
    _add_common_flags(p_sg, use_suppress=True)

    p_ls = sub.add_parser("list", help="Validate store-catalog.json and list packs")
    _add_common_flags(p_ls, use_suppress=True)
    _ = p_ls

    p_vf = sub.add_parser("verify", help="Verify catalog signature, bounds, disk SHA-256s, and core design rules")
    p_vf.add_argument(
        "--repo",
        default=argparse.SUPPRESS,
        help=f"path to ferrocast-store clone (default: {DEFAULT_STORE_DIR})",
    )
    p_vf.add_argument(
        "--pubkey",
        action="append",
        help="Minisign base64 public key string or path to .pub file (repeatable)",
    )
    p_vf.add_argument(
        "--no-sig",
        action="store_true",
        help="Skip minisign signature check (for local unsigned testing only)",
    )
    return ap


def main(argv: list[str] | None = None) -> int:
    ap = build_parser()
    args = ap.parse_args(argv)
    try:
        if args.command == "add":
            with _store_lock(args.repo):
                cmd_add(args)
        elif args.command == "remove":
            with _store_lock(args.repo):
                cmd_remove(args)
        elif args.command == "sync-builtins":
            with _store_lock(args.repo):
                cmd_sync_builtins(args)
        elif args.command == "edit":
            with _store_lock(args.repo):
                cmd_edit(args)
        elif args.command == "pull":
            with _store_lock(args.repo):
                cmd_pull(args)
        elif args.command == "undo":
            with _store_lock(args.repo):
                cmd_undo(args)
        elif args.command == "preview":
            cmd_preview(args)
        elif args.command == "curate":
            with _store_lock(args.repo):
                cmd_curate(args)
        elif args.command == "sign":
            with _store_lock(args.repo):
                cmd_sign(args)
        elif args.command == "list":
            cmd_list(args)
        elif args.command == "verify":
            cmd_verify(args)
        else:
            raise ValidationError(f"unknown command: {args.command}")
    except (ValidationError, OSError) as err:
        print(f"store-add: {err}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
