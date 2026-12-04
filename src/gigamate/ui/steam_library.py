"""Discover installed Steam games from Steam's library metadata."""

from __future__ import annotations

from dataclasses import dataclass
import os
from pathlib import Path
import re
from typing import Dict, Iterator, List, Optional, Tuple


_KEY_VALUE_PAIR = re.compile(r'"((?:\\.|[^"\\])*)"\s*"((?:\\.|[^"\\])*)"')
_SKIPPED_NAME_PARTS = (
    "proton",
    "steam linux runtime",
    "steamworks common redistributables",
)


@dataclass(frozen=True)
class SteamGame:
    """The display and config data for an installed Steam game."""

    appid: str
    name: str

    @property
    def stored_value(self) -> str:
        return f"steam:{self.appid}"


def _key_value_pairs(path: Path) -> Iterator[Tuple[str, str]]:
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return
    for match in _KEY_VALUE_PAIR.finditer(text):
        key, value = match.groups()
        value = value.replace(r'\"', '"').replace(r"\\", "\\")
        yield key, value.strip()


def steam_header_path(appid: str) -> Optional[Path]:
    """Return the cached Steam header image for an app id, if Steam has downloaded it."""
    home = Path.home()
    for root in (home / ".local/share/Steam", home / ".steam/steam"):
        cache = root / "appcache" / "librarycache" / appid
        # Steam keeps some artwork directly in the app folder and some in hashed subfolders.
        for candidate in (cache / "library_header.jpg", *sorted(cache.glob("*/library_header.jpg"))):
            if candidate.is_file():
                return candidate
    return None


def _library_paths() -> Iterator[Path]:
    home = Path.home()
    roots = (home / ".local/share/Steam", home / ".steam/steam")
    seen = set()
    for root in roots:
        library_file = root / "steamapps" / "libraryfolders.vdf"
        if not library_file.is_file():
            continue
        candidates = [root]
        candidates.extend(
            Path(value).expanduser()
            for key, value in _key_value_pairs(library_file)
            if key.casefold() == "path" and value
        )
        for library in candidates:
            real_path = os.path.realpath(os.fspath(library))
            if real_path not in seen:
                seen.add(real_path)
                yield Path(real_path)


def scan_steam_games() -> List[SteamGame]:
    """Return installed games from every configured Steam library."""
    games: Dict[str, SteamGame] = {}
    for library in _library_paths():
        try:
            manifests = sorted((library / "steamapps").glob("appmanifest_*.acf"))
        except OSError:
            continue
        for manifest in manifests:
            values: Dict[str, str] = {}
            for key, value in _key_value_pairs(manifest):
                values.setdefault(key.casefold(), value)
            appid = values.get("appid", "")
            name = values.get("name", "").strip()
            if not appid.isdigit() or not name:
                continue
            if any(part in name.casefold() for part in _SKIPPED_NAME_PARTS):
                continue
            games.setdefault(appid, SteamGame(appid=appid, name=name))
    return sorted(games.values(), key=lambda game: (game.name.casefold(), game.appid))
