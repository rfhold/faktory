"""Bounded failure details for authorized model authors.

Details can quote project source. The worker writes them only to the private file
named by FAKTORY_DIAGNOSTIC_FILE, never to stdout or stderr.
"""

from __future__ import annotations

import json
import linecache
import os
from pathlib import Path
from typing import Final

DIAGNOSTIC_FILE: Final = "FAKTORY_DIAGNOSTIC_FILE"
MAX_MESSAGE: Final = 2_000
MAX_LINE: Final = 200
MAX_FRAMES: Final = 12
CONTEXT_LINES: Final = 2

HINTS: Final = {
    "missing_result": "The entrypoint must assign its geometry or Design to a variable named result.",
    "unsupported_result": "result must be a CadQuery Workplane, Shape or Assembly, or a faktory_design Design.",
    "unsupported_geometry": "Each output needs a CadQuery Workplane, Shape or Assembly.",
    "geometry_failed": "The geometry has no measurable solid. Check for an empty selection or a boolean that removed everything.",
    "export_failed": "The geometry could not be exported as a 3D model.",
    "svg_export_failed": "A projection, drawing or sheet could not be drawn.",
    "invalid_glb": "The exported 3D model is empty or invalid.",
    "invalid_svg": "A generated drawing is empty or invalid.",
    "glb_too_large": "The exported 3D model is too large. Simplify the geometry.",
    "bundle_too_large": "All outputs together are too large. Simplify the geometry or remove outputs.",
    "invalid_facts": "The geometry has a zero or non-finite size or volume.",
    "invalid_utf8": "The entrypoint is not UTF-8 text.",
    "invalid_dependency_source": "A dependency package contains source that cannot be loaded.",
}

_recorded: dict[str, object] | None = None


def reset() -> None:
    global _recorded
    _recorded = None


def _clip(value: str, limit: int) -> str:
    value = "".join(c if c.isprintable() or c in "\n\t" else "?" for c in value)
    return value if len(value) <= limit else value[: limit - 1] + "…"


def _relative(filename: str, roots: tuple[Path, ...]) -> str | None:
    path = Path(filename)
    if not path.is_absolute():
        return None
    for root in roots:
        try:
            return path.resolve().relative_to(root.resolve()).as_posix()
        except (OSError, RuntimeError, ValueError):
            continue
    return None


def _excerpt(filename: str, line: int) -> list[dict[str, object]]:
    lines = linecache.getlines(filename)
    first = max(1, line - CONTEXT_LINES)
    return [
        {"line": number, "text": _clip(lines[number - 1].rstrip("\r\n"), MAX_LINE)}
        for number in range(first, min(len(lines), line + CONTEXT_LINES) + 1)
    ]


def _message(error: BaseException, roots: tuple[Path, ...]) -> str:
    try:
        text = error.msg if isinstance(error, SyntaxError) else str(error)
    except BaseException:
        text = ""
    for root in roots:
        text = text.replace(f"{root}/", "").replace(str(root), ".")
    return _clip(text or "", MAX_MESSAGE)


def describe(error: BaseException, roots: tuple[Path, ...]) -> dict[str, object]:
    """Describe an exception using only frames from project and model packages."""
    linecache.checkcache()
    frames: list[dict[str, object]] = []
    last: tuple[str, int] | None = None
    current = error.__traceback__
    while current is not None:
        filename = current.tb_frame.f_code.co_filename
        relative = _relative(filename, roots)
        if relative is not None:
            last = (filename, current.tb_lineno)
            frames.append(
                {
                    "file": relative,
                    "line": current.tb_lineno,
                    "function": _clip(current.tb_frame.f_code.co_name, 80),
                    "text": _clip(
                        linecache.getline(filename, current.tb_lineno).strip(), MAX_LINE
                    ),
                }
            )
        current = current.tb_next
    if isinstance(error, SyntaxError) and error.filename and error.lineno:
        if _relative(error.filename, roots) is not None:
            last = (error.filename, error.lineno)
    details: dict[str, object] = {
        "type": _clip(type(error).__name__, 80),
        "message": _message(error, roots),
    }
    if last is not None:
        filename, line = last
        details |= {
            "file": _relative(filename, roots),
            "line": line,
            "excerpt": _excerpt(filename, line),
        }
    if len(frames) > MAX_FRAMES:
        frames = frames[:1] + frames[-(MAX_FRAMES - 1) :]
    if frames:
        details["trace"] = frames
    return details


def record(error: BaseException, *roots: Path) -> None:
    """Keep the first failure; later ones are consequences."""
    global _recorded
    if _recorded is None:
        try:
            _recorded = describe(error, roots)
        except BaseException:
            _recorded = {"type": "Error", "message": ""}


def record_message(message: str, file: str | None = None, line: int | None = None) -> None:
    global _recorded
    if _recorded is None:
        _recorded = {"type": "SourceError", "message": _clip(message, MAX_MESSAGE)}
        if file is not None:
            _recorded["file"] = file
        if line is not None:
            _recorded["line"] = line


def report(code: str, output: str | None = None) -> dict[str, object]:
    details: dict[str, object] = {"code": code, **(_recorded or {})}
    if not details.get("message"):
        details["message"] = HINTS.get(code, code.replace("_", " "))
    elif code in HINTS and "file" not in details:
        details["hint"] = HINTS[code]
    if output is not None:
        details["output"] = output
    return details


def publish(code: str, printed: str = "") -> None:
    """Write details for the server when it asked for them."""
    target = os.environ.get(DIAGNOSTIC_FILE)
    if not target:
        return
    details = report(code)
    if printed:
        details["printed"] = printed
    try:
        with open(target, "x", encoding="utf-8") as file:
            json.dump(details, file, allow_nan=False, ensure_ascii=False)
    except (OSError, ValueError):
        pass
