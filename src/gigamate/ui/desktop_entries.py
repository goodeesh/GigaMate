"""Discover launchable desktop applications without depending on a desktop portal."""

from __future__ import annotations

import configparser
from dataclasses import dataclass
import os
from pathlib import Path
import re
import shlex
from typing import List, Optional, Sequence, Tuple


_FIELD_CODES = frozenset({"%u", "%U", "%f", "%F", "%i", "%c", "%k"})
_WRAPPERS = frozenset({"gamemoderun", "mangohud"})
_ENV_ASSIGNMENT = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")
_FLATPAK_OPTIONS_WITH_VALUES = frozenset(
    {
        "--arch",
        "--branch",
        "--command",
        "--runtime",
        "--runtime-version",
    }
)
_LAUNCHER_PREFIXES = ("steam://", "lutris:", "heroic:")


@dataclass(frozen=True)
class DesktopEntry:
    """The display and process-matching data needed by the installed app picker."""

    name: str
    process_name: str
    icon: str = ""
    exec_line: str = ""
    categories: Tuple[str, ...] = ()
    launcher: bool = False
    desktop_id: str = ""

    @property
    def match_name(self) -> str:
        """Return the name saved for matching Linux's 15-character ``comm``."""
        return self.process_name[:15]


def _basename(token: str) -> str:
    return token.replace("\\", "/").rsplit("/", 1)[-1].strip()


def _localized_name(group: configparser.SectionProxy) -> str:
    locale = (
        os.environ.get("LC_ALL")
        or os.environ.get("LC_MESSAGES")
        or os.environ.get("LANG")
        or ""
    ).strip()
    locale = locale.split(".", 1)[0]
    candidates = []
    if locale and locale not in ("C", "POSIX"):
        candidates.append(locale)
        language = re.split(r"[_@]", locale, maxsplit=1)[0]
        if language and language not in candidates:
            candidates.append(language)
    for candidate in candidates:
        value = group.get(f"Name[{candidate}]", "").strip()
        if value:
            return value
    return group.get("Name", "").strip()


def _command_index(tokens: Sequence[str]) -> Optional[int]:
    """Find the real command after environment assignments and known wrappers."""
    index = 0
    while index < len(tokens):
        token = tokens[index]
        command = _basename(token).casefold()
        if _ENV_ASSIGNMENT.match(token) and index + 1 < len(tokens):
            index += 1
            continue
        if command in _WRAPPERS and index + 1 < len(tokens):
            index += 1
            continue
        if command == "env" and index + 1 < len(tokens):
            index += 1
            while index < len(tokens):
                token = tokens[index]
                if _ENV_ASSIGNMENT.match(token):
                    index += 1
                elif token in ("-u", "--unset"):
                    index += 2
                elif token == "--":
                    index += 1
                    break
                elif token.startswith("-"):
                    index += 1
                else:
                    break
            continue
        return index if index < len(tokens) else None
    return None


def _flatpak_app_id(arguments: Sequence[str]) -> str:
    try:
        run_index = arguments.index("run")
    except ValueError:
        return ""
    args = arguments[run_index + 1 :]
    index = 0
    while index < len(args):
        token = args[index]
        if token == "--":
            return args[index + 1] if index + 1 < len(args) else ""
        if token in _FLATPAK_OPTIONS_WITH_VALUES:
            index += 2
            continue
        if token.startswith("-"):
            index += 1
            continue
        return _basename(token)
    return ""


def process_name_from_exec(exec_line: str) -> Tuple[str, bool]:
    """Return ``(process_name, is_launcher)`` derived from a desktop Exec line."""
    try:
        tokens = [
            token
            for token in shlex.split(exec_line, comments=False, posix=True)
            if token not in _FIELD_CODES
        ]
    except ValueError:
        return "", False
    command_index = _command_index(tokens)
    if command_index is None:
        return "", False

    command = _basename(tokens[command_index])
    arguments = tokens[command_index + 1 :]
    process_name = command
    if command.casefold() == "flatpak":
        process_name = _flatpak_app_id(arguments) or command
    launcher = any(token.casefold().startswith(_LAUNCHER_PREFIXES) for token in arguments)
    return process_name, launcher


def steam_app_id_from_exec(exec_line: str) -> Optional[str]:
    """Return the app id launched by a Steam desktop entry, if present."""
    try:
        tokens = [
            token
            for token in shlex.split(exec_line, comments=False, posix=True)
            if token not in _FIELD_CODES
        ]
    except ValueError:
        return None
    command_index = _command_index(tokens)
    if command_index is None or _basename(tokens[command_index]).casefold() != "steam":
        return None
    arguments = tokens[command_index + 1 :]
    for index, argument in enumerate(arguments):
        match = re.fullmatch(r"steam://rungameid/(\d+)/?", argument, flags=re.IGNORECASE)
        if match:
            return match.group(1)
        if (
            argument.casefold() == "-applaunch"
            and index + 1 < len(arguments)
            and arguments[index + 1].isdigit()
        ):
            return arguments[index + 1]
    return None


def _parse_desktop_file(path: Path, desktop_id: str) -> Optional[DesktopEntry]:
    parser = configparser.RawConfigParser(interpolation=None, strict=False)
    parser.optionxform = str
    try:
        with path.open("r", encoding="utf-8", errors="replace") as stream:
            parser.read_file(stream)
        if not parser.has_section("Desktop Entry"):
            return None
        group = parser["Desktop Entry"]
        if group.get("Type", "").strip() != "Application":
            return None
        if group.get("NoDisplay", "false").strip().casefold() == "true":
            return None
        if group.get("Hidden", "false").strip().casefold() == "true":
            return None
        name = _localized_name(group)
        exec_line = group.get("Exec", "").strip()
        process_name, launcher = process_name_from_exec(exec_line)
        if not name or not process_name:
            return None
        categories = tuple(
            category.strip()
            for category in group.get("Categories", "").split(";")
            if category.strip()
        )
        return DesktopEntry(
            name=name,
            process_name=process_name,
            icon=group.get("Icon", "").strip(),
            exec_line=exec_line,
            categories=categories,
            launcher=launcher,
            desktop_id=desktop_id,
        )
    except (OSError, configparser.Error, UnicodeError):
        return None


def _application_dirs() -> List[Path]:
    data_home = Path(os.environ.get("XDG_DATA_HOME") or "~/.local/share").expanduser()
    configured_dirs = os.environ.get("XDG_DATA_DIRS") or "/usr/local/share:/usr/share"
    system_dirs = [Path(item).expanduser() for item in configured_dirs.split(":") if item]

    # All user-owned locations take precedence over every system location.
    candidates = [
        data_home / "applications",
        data_home / "flatpak" / "exports" / "share" / "applications",
        *(directory / "applications" for directory in system_dirs),
        Path("/var/lib/flatpak/exports/share/applications"),
    ]
    directories: List[Path] = []
    seen = set()
    for directory in candidates:
        key = str(directory.absolute())
        if key not in seen:
            directories.append(directory)
            seen.add(key)
    return directories


def scan_desktop_entries() -> List[DesktopEntry]:
    """Scan XDG and Flatpak application dirs, respecting desktop-file ID precedence."""
    entries: List[DesktopEntry] = []
    seen_ids = set()
    for directory in _application_dirs():
        for root, dirnames, filenames in os.walk(directory, onerror=lambda _error: None):
            dirnames.sort()
            for filename in sorted(filenames):
                if not filename.endswith(".desktop"):
                    continue
                path = Path(root) / filename
                try:
                    relative = path.relative_to(directory)
                except ValueError:
                    continue
                desktop_id = relative.as_posix().replace("/", "-")
                if desktop_id in seen_ids:
                    continue
                # A hidden or invalid user file still masks a lower-priority file.
                seen_ids.add(desktop_id)
                entry = _parse_desktop_file(path, desktop_id)
                if entry is not None:
                    entries.append(entry)
    entries.sort(key=lambda entry: (entry.name.casefold(), entry.process_name.casefold(), entry.desktop_id))
    return entries
