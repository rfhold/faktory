from __future__ import annotations

import math
import re
from collections.abc import Iterable
from dataclasses import dataclass
from typing import Final

_OUTPUT_ID: Final = re.compile(r"^[a-z0-9]+(?:-[a-z0-9]+)*$")
_ROLES: Final = frozenset(("assembly", "part", "tool"))
_Point = tuple[float, float, float]

# Signed screen right and up axes, matching the HLR projector.
VIEW_AXES: Final = {
    "front": ("x", "z"),
    "back": ("-x", "z"),
    "left": ("-y", "z"),
    "right": ("y", "z"),
    "top": ("x", "y"),
    "bottom": ("x", "-y"),
}


@dataclass(frozen=True, slots=True)
class Overall:
    axis: str

    def __post_init__(self) -> None:
        if self.axis not in ("x", "y", "z"):
            raise ValueError("overall axis must be x, y, or z")


def _check_point(point: _Point) -> None:
    if not isinstance(point, tuple) or len(point) != 3 or not all(
        type(n) in (int, float) and math.isfinite(n) for n in point
    ):
        raise ValueError("anchors must be finite (x, y, z) tuples")


@dataclass(frozen=True, slots=True)
class Label:
    text: str
    anchor: _Point

    def __post_init__(self) -> None:
        _check_point(self.anchor)
        if type(self.text) is not str or not self.text.strip():
            raise ValueError("label requires nonempty text")


@dataclass(frozen=True, slots=True)
class Lens(Label):
    zoom: int = 4

    def __post_init__(self) -> None:
        Label.__post_init__(self)
        if type(self.zoom) is not int or not 2 <= self.zoom <= 16:
            raise ValueError("lens zoom must be an integer from 2 to 16")


@dataclass(frozen=True, slots=True)
class Arrow:
    start: _Point
    end: _Point

    def __post_init__(self) -> None:
        _check_point(self.start)
        _check_point(self.end)
        if self.start == self.end:
            raise ValueError("arrow endpoints must differ")


@dataclass(frozen=True, slots=True)
class Linear:
    start: _Point
    end: _Point

    def __post_init__(self) -> None:
        _check_point(self.start)
        _check_point(self.end)
        if sum(a != b for a, b in zip(self.start, self.end)) != 1:
            raise ValueError("linear dimensions must span exactly one axis")

    @property
    def axis(self) -> str:
        return next(
            axis for axis, a, b in zip("xyz", self.start, self.end) if a != b
        )


@dataclass(frozen=True, slots=True, init=False)
class Drawing:
    view: str
    dimensions: tuple[Overall | Linear, ...]
    units: str
    annotations: tuple[Label | Arrow, ...]

    def __init__(
        self, view: str, dimensions: Iterable[Overall | Linear], units: str = "mm",
        *, annotations: Iterable[Label | Arrow] = (),
    ) -> None:
        if view not in VIEW_AXES and view != "iso":
            raise ValueError("drawing requires a principal view or iso")
        if units not in ("mm", "in"):
            raise ValueError("drawing units must be mm or in")
        values = tuple(dimensions)
        notes = tuple(annotations)
        if not values and not notes:
            raise ValueError("a drawing requires dimensions or annotations")
        if view == "iso" and values:
            raise ValueError("dimensions require a principal view")
        if len(values) > 12 or len(notes) > 12:
            raise ValueError("at most 12 dimensions and 12 annotations")
        if any(type(note) not in (Label, Lens, Arrow) for note in notes):
            raise TypeError("expected Label, Lens or Arrow")
        if sum(type(note) is Lens for note in notes) > 2:
            raise ValueError("at most two lenses per drawing")
        counts = {"x": 0, "y": 0, "z": 0}
        for value in values:
            if type(value) not in (Overall, Linear):
                raise TypeError("expected Overall or Linear")
            if value.axis not in [axis[-1] for axis in VIEW_AXES[view]]:
                raise ValueError("dimension axis is perpendicular to the view")
            counts[value.axis] += 1
            if counts[value.axis] > 6:
                raise ValueError("at most six dimensions per axis")
        object.__setattr__(self, "view", view)
        object.__setattr__(self, "dimensions", values)
        object.__setattr__(self, "units", units)
        object.__setattr__(self, "annotations", notes)


class Output:
    __slots__ = ("drawing", "geometry", "output_id", "primary", "printable", "role")

    def __init__(
        self,
        output_id: str,
        role: str,
        geometry: object,
        primary: bool = False,
        *,
        printable: bool = False,
        drawing: Drawing | None = None,
    ) -> None:
        if not isinstance(output_id, str):
            raise TypeError("output_id must be a string")
        if len(output_id.encode("ascii", errors="ignore")) != len(output_id):
            raise ValueError("output_id must contain only ASCII characters")
        if len(output_id) > 64 or _OUTPUT_ID.fullmatch(output_id) is None:
            raise ValueError("invalid output_id")
        if not isinstance(role, str):
            raise TypeError("role must be a string")
        if role not in _ROLES:
            raise ValueError("invalid role")
        if not isinstance(primary, bool):
            raise TypeError("primary must be a boolean")
        if not isinstance(printable, bool):
            raise TypeError("printable must be a boolean")
        if drawing is not None and type(drawing) is not Drawing:
            raise TypeError("drawing must be a Drawing")
        self.drawing = drawing
        self.output_id = output_id
        self.role = role
        self.geometry = geometry
        self.primary = primary
        self.printable = printable


def _rows(values: Iterable[Iterable[str]], limit: int, columns: int | None = None):
    if isinstance(values, (str, bytes)):
        raise TypeError("expected sheet rows")
    rows = []
    for value in values:
        if len(rows) == limit:
            raise ValueError("too many sheet rows")
        if isinstance(value, (str, bytes)):
            raise TypeError("expected a row of strings")
        row = tuple(value)
        if columns is None:
            columns = len(row)
        if not 2 <= columns <= 6 or len(row) != columns:
            raise ValueError("invalid sheet column count")
        if any(type(cell) is not str or not cell.strip() for cell in row):
            raise ValueError("sheet cells must be nonempty strings")
        rows.append(row)
    return tuple(rows)


@dataclass(frozen=True, slots=True, init=False)
class Sheet:
    title: str
    description: str
    drawings: tuple[tuple[str, str], ...]
    table: tuple[tuple[str, ...], ...]
    steps: tuple[tuple[str, str], ...]

    def __init__(
        self,
        title: str,
        *,
        drawings: Iterable[tuple[str, str]],
        description: str = "",
        table: Iterable[Iterable[str]] = (),
        steps: Iterable[tuple[str, str]] = (),
    ) -> None:
        if type(title) is not str or not title.strip() or type(description) is not str:
            raise ValueError("expected a sheet title and string description")
        figures = _rows(drawings, 2, 2)
        if not figures or len({key for key, _ in figures}) != len(figures):
            raise ValueError("expected one or two distinct drawing references")
        rows = _rows(table, 8)
        if len(rows) == 1:
            raise ValueError("expected a table header and at least one data row")
        object.__setattr__(self, "title", title)
        object.__setattr__(self, "description", description)
        object.__setattr__(self, "drawings", figures)
        object.__setattr__(self, "table", rows)
        object.__setattr__(self, "steps", _rows(steps, 6, 2))


class Design:
    __slots__ = ("outputs", "instructions")

    def __init__(
        self,
        outputs: Iterable[Output],
        *,
        instructions: Sheet | list[Sheet] | tuple[Sheet, ...] | None = None,
    ) -> None:
        if isinstance(outputs, (str, bytes)):
            raise TypeError("outputs must be an iterable of Output values")
        try:
            values = tuple(outputs)
        except TypeError as error:
            raise TypeError("outputs must be an iterable of Output values") from error
        if not 1 <= len(values) <= 64:
            raise ValueError("a design must contain 1 through 64 outputs")
        if any(type(output) is not Output for output in values):
            raise TypeError("outputs must contain only Output values")
        if len({output.output_id for output in values}) != len(values):
            raise ValueError("output_id values must be unique")
        if sum(output.primary for output in values) != 1:
            raise ValueError("a design must have exactly one primary output")
        if isinstance(instructions, (list, tuple)):
            instructions = tuple(instructions)
            if not 1 <= len(instructions) <= 8:
                raise ValueError("instructions must contain 1 through 8 sheets")
        elif instructions is not None and type(instructions) is not Sheet:
            raise TypeError("instructions must be a Sheet or a sequence of sheets")
        self.outputs = values
        self.instructions = instructions
        drawings = {o.output_id for o in values if o.drawing is not None}
        for sheet in self.sheets:
            if type(sheet) is not Sheet:
                raise TypeError("instructions must contain only Sheet values")
            if any(key not in drawings for key, _ in sheet.drawings):
                raise ValueError("sheet references an output without a drawing")

    @property
    def sheets(self) -> tuple[Sheet, ...]:
        if self.instructions is None:
            return ()
        if isinstance(self.instructions, Sheet):
            return (self.instructions,)
        return self.instructions


__all__ = ["Arrow", "Design", "Drawing", "Label", "Lens", "Linear", "Output", "Overall", "Sheet"]
