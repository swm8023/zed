"""Build a cacheable snapshot of the current Web appearance."""

from base64 import b64decode, b64encode
from dataclasses import dataclass
import gzip
from hashlib import sha256
import json
import re
import struct

import brotli


MAX_PROFILE_BYTES = 24 * 1024 * 1024
BINARY_PROFILE_MEDIA_TYPE = "application/vnd.zed.web-profile"
FONT_EXTENSIONS = {".ttf", ".otf", ".ttc"}

# Match quoted strings first so comment markers and commas inside them survive.
JSONC_TOKEN = re.compile(r'"(?:\\.|[^"\\])*"|//[^\r\n]*|/\*[\s\S]*?\*/')
JSON_TRAILING_COMMA = re.compile(r'"(?:\\.|[^"\\])*"|,(?=\s*[}\]])')


def parse_jsonc(text):
    without_comments = JSONC_TOKEN.sub(lambda match: match[0] if match[0][0] == '"' else " ", text)
    return json.loads(
        JSON_TRAILING_COMMA.sub(lambda match: match[0] if match[0][0] == '"' else "", without_comments)
    )


def read_global_config(root):
    config = {"assets": {}}
    if root is None:
        return config

    remaining = MAX_PROFILE_BYTES

    def read(path):
        nonlocal remaining
        resolved = path.resolve(strict=True)
        if not resolved.is_relative_to(root):
            raise ValueError("Global configuration files must stay within the configured directory")
        with resolved.open("rb") as stream:
            data = stream.read(remaining + 1)
        remaining -= len(data)
        if remaining < 0:
            raise ValueError("Global configuration exceeds the size limit")
        return data

    def add_asset(path, data):
        key = path.relative_to(root).as_posix()
        config["assets"][key] = b64encode(data).decode("ascii")

    for key in ("settings", "keymap"):
        path = root / f"{key}.json"
        if path.is_file():
            config[key] = read(path).decode("utf-8-sig")

    settings = parse_jsonc(config.get("settings", "{}"))
    if not isinstance(settings, dict):
        raise ValueError("Global settings must be a JSON object")
    if isinstance(settings, dict):
        for key in ("theme", "icon_theme", "theme_overrides", "experimental.theme_overrides"):
            settings.pop(key, None)
        if "settings" in config:
            config["settings"] = json.dumps(settings, separators=(",", ":"))
    for path in sorted((root / "fonts").rglob("*")):
        if path.suffix.lower() in FONT_EXTENSIONS and path.is_file():
            add_asset(path, read(path))
    return config


@dataclass(frozen=True)
class ProfilePayload:
    body: bytes
    brotli_body: bytes
    gzip_body: bytes
    etag: str
    media_type: str

    @classmethod
    def compress(cls, body, etag, media_type):
        return cls(body, brotli.compress(body, quality=11),
                   gzip.compress(body, compresslevel=6, mtime=0), etag, media_type)


def encode_binary_profile(config):
    assets = {name: b64decode(payload) for name, payload in config["assets"].items()}
    manifest = json.dumps({**config, "assets": {name: len(asset) for name, asset in assets.items()}},
                          separators=(",", ":")).encode()
    return b"".join((b"ZCFG\x01", struct.pack("<I", len(manifest)), manifest, *assets.values()))


@dataclass(frozen=True)
class ProfileSnapshot:
    json_payload: ProfilePayload
    binary_payload: ProfilePayload
    @classmethod
    def load(cls, root, previous=None):
        config = read_global_config(root)
        body = json.dumps(config, separators=(",", ":")).encode()
        digest = sha256(body).hexdigest()
        etag = f'W/"{digest}"'
        if previous is not None and previous.json_payload.etag == etag:
            return previous
        return cls(
            json_payload=ProfilePayload.compress(body, etag, "application/json"),
            binary_payload=ProfilePayload.compress(encode_binary_profile(config),
                                                   f'W/"{digest}-binary-1"', BINARY_PROFILE_MEDIA_TYPE),
        )


def is_profile_path(root, path):
    relative = path.relative_to(root)
    if len(relative.parts) == 1:
        return relative.name in ("settings.json", "keymap.json", "fonts")
    return relative.parts[0] == "fonts" and (not relative.suffix or relative.suffix.lower() in FONT_EXTENSIONS)
