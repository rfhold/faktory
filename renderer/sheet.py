from __future__ import annotations

from renderer.page import _GLYPHS, _ACCENT, _INK, render_page
from renderer.faktory_design.v1 import Sheet

_SLATE = "#4a4d55"
_PALE = "#c4c7cd"
_LETTERS = {
    **_GLYPHS,
    "A": "M0 22L7 0L14 22M3 14H11",
    "B": "M0 0V22H8Q14 22 14 16T8 10H0H7Q13 10 13 5T7 0Z",
    "C": "M14 5Q13 0 7 0Q0 0 0 7V15Q0 22 7 22Q13 22 14 17",
    "D": "M0 0V22H6Q14 22 14 14V8Q14 0 6 0Z",
    "E": "M14 0H0V22H14M0 10H11",
    "F": "M14 0H0V22M0 10H11",
    "G": "M14 5Q13 0 7 0Q0 0 0 7V15Q0 22 7 22T14 15V12H8",
    "H": "M0 0V22M0 11H14M14 0V22",
    "I": "M0 0H8M4 0V22M0 22H8",
    "J": "M12 0V16Q12 22 6 22T0 16",
    "K": "M0 0V22M14 0L0 14M6 8L14 22",
    "L": "M0 0V22H13",
    "M": "M0 22V0L8 15L16 0V22",
    "N": "M0 22V0L14 22V0",
    "O": _GLYPHS["0"],
    "P": "M0 22V0H8Q14 0 14 6T8 12H0",
    "Q": _GLYPHS["0"] + "M9 16L15 23",
    "R": "M0 22V0H8Q14 0 14 6T8 12H0M8 12L14 22",
    "S": "M14 4Q12 0 7 0Q0 0 0 5Q0 10 7 11T14 17Q14 22 7 22Q2 22 0 18",
    "T": "M0 0H14M7 0V22",
    "U": "M0 0V15Q0 22 7 22T14 15V0",
    "V": "M0 0L7 22L14 0",
    "W": "M0 0L4 22L9 7L14 22L18 0",
    "X": "M0 0L14 22M0 22L14 0",
    "Y": "M0 0L7 12L14 0M7 12V22",
    "Z": "M0 0H14L0 22H14",
    "'": "M2 0L0 7",
    ",": "M3 20L0 26",
    ":": "M1 6V7M1 19V20",
    ";": "M3 6V7M3 19L0 25",
    "-": "M0 11H11",
    "_": "M0 22H14",
    "+": "M0 11H14M7 4V18",
    "=": "M0 7H14M0 15H14",
    "(": "M6 0Q-4 11 6 22",
    ")": "M0 0Q10 11 0 22",
    "[": "M6 0H0V22H6",
    "]": "M0 0H6V22H0",
    "!": "M1 0V14M1 21V22",
    "?": "M0 5Q0 0 6 0T12 5Q12 8 9 10T6 15M6 21V22",
    "&": "M15 22L4 8Q-1 0 6 0T8 9L3 12Q-4 18 4 22Q11 24 15 12",
    "#": "M5 0L1 22M14 0L10 22M0 7H16M0 15H16",
    "%": "M0 22L14 0M3 0A3 4 0 1 0 3 8A3 4 0 1 0 3 0M11 14A3 4 0 1 0 11 22A3 4 0 1 0 11 14",
    "°": "M4 0A4 4 0 1 0 4 8A4 4 0 1 0 4 0",
}
_ADVANCE = {
    " ": 11, ".": 8, ",": 9, "'": 9, '"': 15, ":": 8, ";": 9, "!": 8,
    "(": 12, ")": 12, "[": 12, "]": 12, "-": 17, "°": 14, "I": 14,
    "M": 22, "W": 24, "#": 22, "&": 22,
}
_ALIASES = str.maketrans({
    "×": "X", "–": "-", "—": "-", "−": "-", "′": "'", "’": "'", "‘": "'",
    "″": '"', "“": '"', "”": '"', "¼": " 1/4", "½": " 1/2", "¾": " 3/4",
})


def _normalize(value: str) -> str:
    if len(value) > 512:
        raise ValueError("sheet text too long")
    text = " ".join(value.translate(_ALIASES).upper().split())
    if any(c not in _LETTERS for c in text):
        raise ValueError("unsupported sheet character")
    return text


def _width(text: str, size: int) -> float:
    return sum(_ADVANCE.get(c, 20) for c in text) * size / 22


def _line(text: str, x: float, y: float, size: int, width: float, color=_INK, weight=2.6):
    if _width(text, size) > width:
        raise ValueError("sheet line too wide")
    paths = []
    cursor = 0
    for c in text:
        if c != " ":
            paths.append(f'<path transform="translate({cursor} 0)" d="{_LETTERS[c]}"/>')
        cursor += _ADVANCE.get(c, 20)
    return (
        f'<g transform="translate({x} {y}) scale({size / 22})" '
        f'stroke="{color}" stroke-width="{weight}">{"".join(paths)}</g>'
    )


def _wrap(value: str, width: int, size: int = 18) -> list[str]:
    lines = []
    for word in _normalize(value).split():
        if lines and _width(lines[-1] + " " + word, size) <= width:
            lines[-1] += " " + word
        else:
            lines.append(word)
    return lines


def _rule(y: float) -> str:
    return f'<path d="M48 {y}H1152" stroke="{_SLATE}" stroke-width="1.5"/>'


def _table(rows: tuple[tuple[str, ...], ...], top: float) -> str:
    columns = [list(map(_normalize, column)) for column in zip(*rows)]
    widths = [max(_width(cell, 18) for cell in column) + 36 for column in columns]
    extra = (1104 - sum(widths)) / len(columns)
    if extra < 0:
        raise ValueError("sheet table too wide")
    bottom = top + len(rows) * 52
    parts = [f'<rect x="48" y="{top}" width="1104" height="52" fill="#1c1d20"/>']
    parts.extend(_rule(top + i * 52) for i in range(len(rows) + 1))
    x = 48
    for column, width in zip(columns, widths):
        if x > 48:
            parts.append(f'<path d="M{x} {top}V{bottom}" stroke="{_SLATE}"/>')
        for i, cell in enumerate(column):
            parts.append(_line(cell, x + 18, top + i * 52 + 17, 18, width,
                               _INK if i else _ACCENT, 2.6 if i else 3.2))
        x += width + extra
    return "".join(parts)


def render_sheet(sheet: Sheet, figures: dict[str, str], page_number: int = 1) -> str:
    page = [
        '<g fill="none" stroke-linejoin="round" stroke-linecap="round">',
        _line("FAKTORY", 48, 40, 18, 200, _ACCENT, 3.4),
        _line(f"ASSEMBLY / {page_number:02}", 952, 40, 18, 200, _PALE),
        _rule(80),
        _line(_normalize(sheet.title), 48, 116, 38, 1104, weight=3.2),
    ]
    y = 190
    for line in _wrap(sheet.description, 1104):
        page.append(_line(line, 48, y, 18, 1104, _PALE))
        y += 31
    steps = [(_normalize(title), _wrap(body, 522)) for title, body in sheet.steps]
    pairs = [steps[i:i + 2] for i in range(0, len(steps), 2)]
    heights = [88 + 31 * max(len(lines) for _, lines in pair) for pair in pairs]
    table_height = 52 * len(sheet.table) + 44 if sheet.table else 0
    available = 1552 - y - table_height - sum(heights)
    if available < 488:
        raise ValueError("instructions exceed one sheet")

    count = len(sheet.drawings)
    width = 1104 // count
    scale = min(width / 1200, (available - 108) / 900)
    gap = (available - 108 - scale * 900) / (len(pairs) + 2)
    page.append(_rule(y + 8))
    if count == 2:
        page.append(f'<path d="M600 {y+8}v{64 + scale*900 + gap}" stroke="{_SLATE}"/>')
    for i, (key, caption) in enumerate(sheet.drawings):
        x = 48 + i * width
        page.append(_line("AB"[i], x + 18, y + 34, 19, 30, _ACCENT, 3.2))
        page.append(_line(_normalize(caption), x + 60, y + 34, 19, width - 72))
        page.append(
            f'<g transform="translate({x + width/2 - 600*scale} {y+72+gap/2}) '
            f'scale({scale})">{figures[key]}</g>'
        )
    y += 108 + 900 * scale + 2 * gap
    if sheet.table:
        page.append(_table(sheet.table, y))
        y += table_height
    for row, (pair, height) in enumerate(zip(pairs, heights)):
        page.append(_rule(y))
        for col, (title, lines) in enumerate(pair):
            x = 48 + col * 582
            page.append(_line(f"{row*2 + col + 1:02}", x, y + 24, 23, 50, _ACCENT, 3.4))
            page.append(_line(title, x + 62, y + 24, 23, 460, weight=3.4))
            for i, line in enumerate(lines):
                page.append(_line(line, x, y + 70 + i * 31, 18, 522, _PALE))
        y += height + gap
    page.extend([_rule(1552), "</g>"])
    return render_page("".join(page), 1600)
