"""Looks and measurements of a loaded design, without a complete output bundle."""

from __future__ import annotations

import math
from collections.abc import Iterator
from dataclasses import dataclass
from typing import Final

import cadquery as cq
from OCP.BRepExtrema import BRepExtrema_DistShapeShape

MAX_LOOKS: Final = 8
MAX_MEASURES: Final = 32
MAX_PARTS: Final = 128
MAX_CLASHES: Final = 32
CLASH_VOLUME: Final = 1e-3
AXES: Final = ("x", "y", "z")
ISO_ELEVATION: Final = math.degrees(math.asin(1 / math.sqrt(3)))
# Azimuth 0 looks at the front (camera at -Y); 90 looks at the right side.
ANGLES: Final = {
    "iso": (45.0, ISO_ELEVATION),
    "iso-back": (225.0, ISO_ELEVATION),
    "iso-left": (-45.0, ISO_ELEVATION),
    "iso-below": (45.0, -ISO_ELEVATION),
    "front": (0.0, 0.0),
    "right": (90.0, 0.0),
    "back": (180.0, 0.0),
    "left": (270.0, 0.0),
    "top": (0.0, 90.0),
    "bottom": (0.0, -90.0),
}


class RequestError(ValueError):
    """A problem in one look or measurement that the caller can correct."""


@dataclass(frozen=True)
class Part:
    path: str
    shape: cq.Shape
    color: cq.Color | None


def as_assembly(geometry: object) -> cq.Assembly:
    if isinstance(geometry, cq.Assembly):
        return geometry
    return cq.Assembly(geometry, name="result")


def _walk(
    assembly: cq.Assembly, prefix: str, parent: cq.Location, color: cq.Color | None
) -> Iterator[Part]:
    location = parent * assembly.loc
    color = assembly.color or color
    shapes = assembly.shapes
    if shapes:
        shape = shapes[0] if len(shapes) == 1 else cq.Compound.makeCompound(shapes)
        yield Part(prefix, shape.moved(location), color)
    for index, child in enumerate(assembly.children):
        name = str(child.name or index).replace("/", "-")
        yield from _walk(child, f"{prefix}/{name}", location, color)


def parts(output_id: str, geometry: object) -> list[Part]:
    found = list(_walk(as_assembly(geometry), output_id, cq.Location(), None))
    if len(found) > MAX_PARTS:
        raise RequestError(f"{output_id} has more than {MAX_PARTS} parts")
    return found


class Shapes:
    """Resolve "output" or "output/child/child" paths to placed shapes."""

    def __init__(self, outputs: dict[str, object]) -> None:
        self.outputs = outputs
        self._parts: dict[str, list[Part]] = {}

    def parts(self, output_id: str) -> list[Part]:
        if output_id not in self.outputs:
            known = ", ".join(self.outputs)
            raise RequestError(f"no output named {output_id}; outputs: {known}")
        if output_id not in self._parts:
            self._parts[output_id] = parts(output_id, self.outputs[output_id])
        return self._parts[output_id]

    def select(self, target: object) -> list[Part]:
        if not isinstance(target, str) or not target:
            raise RequestError("name an output, or a part as output/part")
        every = self.parts(target.partition("/")[0])
        chosen = [p for p in every if p.path == target or p.path.startswith(f"{target}/")]
        if not chosen:
            known = ", ".join(p.path for p in every[:20])
            raise RequestError(f"no part named {target}; parts: {known}")
        return chosen

    def shape(self, target: object) -> cq.Shape:
        chosen = self.select(target)
        if len(chosen) == 1:
            return chosen[0].shape
        return cq.Compound.makeCompound([p.shape for p in chosen])


def _number(value: object, name: str) -> float:
    if type(value) not in (int, float) or not math.isfinite(value) or abs(value) > 1e6:
        raise RequestError(f"{name} must be a number")
    return float(value)


def bounds(shape: cq.Shape) -> dict[str, list[float]]:
    box = shape.BoundingBox()
    return {
        "min": [box.xmin, box.ymin, box.zmin],
        "max": [box.xmax, box.ymax, box.zmax],
    }


def _rounded(value: float) -> float:
    return round(value, 4) + 0.0


def _point(point: object) -> list[float]:
    return [_rounded(point.X()), _rounded(point.Y()), _rounded(point.Z())]


def _volume(shape: cq.Shape) -> float:
    return sum(solid.Volume() for solid in shape.Solids())


def _boxes_apart(first: cq.Shape, second: cq.Shape) -> bool:
    return _apart(bounds(first), bounds(second))


def _apart(a: dict[str, list[float]], b: dict[str, list[float]]) -> bool:
    return any(a["min"][i] >= b["max"][i] or b["min"][i] >= a["max"][i] for i in range(3))


def _common(first: cq.Shape, second: cq.Shape) -> cq.Shape | None:
    # The kernel drops solids when one argument holds solids that overlap, so take them in pairs.
    found = []
    others = [(solid, bounds(solid)) for solid in second.Solids()]
    for one in first.Solids():
        box = bounds(one)
        for other, other_box in others:
            if _apart(box, other_box):
                continue
            # With flush faces the kernel can return a bare shell for one argument order.
            for a, b in ((one, other), (other, one)):
                common = a.intersect(b)
                if common and _volume(common) > 0:
                    found += common.Solids()
                    break
    return cq.Compound.makeCompound(found) if found else None


def _overlap(first: cq.Shape, second: cq.Shape) -> tuple[float, dict | None]:
    if _boxes_apart(first, second):
        return 0.0, None
    common = _common(first, second)
    volume = _volume(common) if common else 0.0
    if common is None or volume <= CLASH_VOLUME:
        return 0.0, None
    box = bounds(common)
    return volume, {key: [_rounded(v) for v in value] for key, value in box.items()}


def _size(shape: cq.Shape) -> dict[str, object]:
    box = bounds(shape)
    return {
        "size_mm": [_rounded(b - a) for a, b in zip(box["min"], box["max"])],
        "min": [_rounded(v) for v in box["min"]],
        "max": [_rounded(v) for v in box["max"]],
        "volume_mm3": _rounded(_volume(shape)),
        "surface_mm2": _rounded(shape.Area()),
        "solids": len(shape.Solids()),
        "valid": bool(shape.isValid()),
    }


def _between(first: cq.Shape, second: cq.Shape) -> dict[str, object]:
    nearest = BRepExtrema_DistShapeShape(first.wrapped, second.wrapped)
    if not nearest.IsDone() or nearest.NbSolution() < 1:
        raise RequestError("the distance could not be computed")
    volume, where = _overlap(first, second)
    a, b = bounds(first), bounds(second)
    result: dict[str, object] = {
        "distance_mm": 0.0 if volume else _rounded(nearest.Value()),
        "nearest": [_point(nearest.PointOnShape1(1)), _point(nearest.PointOnShape2(1))],
        "overlap_mm3": _rounded(volume),
        # A negative gap means the boxes share that much of the axis.
        "box_gap_mm": {
            axis: _rounded(max(a["min"][i] - b["max"][i], b["min"][i] - a["max"][i]))
            for i, axis in enumerate(AXES)
        },
    }
    if where is not None:
        result["overlap_box"] = where
    return result


def _clashes(chosen: list[Part]) -> dict[str, object]:
    found = []
    checked = 0
    for index, first in enumerate(chosen):
        for second in chosen[index + 1 :]:
            checked += 1
            volume, where = _overlap(first.shape, second.shape)
            if where is not None:
                found.append(
                    {"a": first.path, "b": second.path, "overlap_mm3": _rounded(volume), "box": where}
                )
    found.sort(key=lambda item: -item["overlap_mm3"])
    return {"pairs_checked": checked, "clashes": found[:MAX_CLASHES], "clash_count": len(found)}


def _section(shape: cq.Shape, cut: tuple[int, float, bool]) -> dict[str, object]:
    axis, at, _ = cut
    normal = tuple(float(i == axis) for i in range(3))
    box = bounds(shape)
    origin = tuple(at if i == axis else (box["min"][i] + box["max"][i]) / 2 for i in range(3))
    span = 4 * max(1.0, *(b - a for a, b in zip(box["min"], box["max"])))
    face = cq.Face.makePlane(span, span, origin, normal)
    common = face.intersect(*shape.Solids()) if shape.Solids() else None
    area = common.Area() if common else 0.0
    result: dict[str, object] = {"axis": AXES[axis], "at": at, "area_mm2": _rounded(area)}
    if area > 0:
        result["box"] = {k: [_rounded(v) for v in value] for k, value in bounds(common).items()}
    return result


def _cut(value: object) -> tuple[int, float, bool]:
    if not isinstance(value, dict) or not {"axis", "at"} <= set(value) <= {"axis", "at", "keep"}:
        raise RequestError("a cut needs axis and at, and optionally keep")
    if value["axis"] not in AXES:
        raise RequestError("cut axis must be x, y or z")
    keep = value.get("keep", "below")
    if keep not in ("below", "above"):
        raise RequestError("cut keep must be below or above")
    return AXES.index(value["axis"]), _number(value["at"], "cut at"), keep == "above"


def measure(shapes: Shapes, request: object) -> dict[str, object]:
    if not isinstance(request, dict) or not set(request) <= {"kind", "a", "b", "axis", "at"}:
        raise RequestError("a measurement accepts kind, a, b, axis and at")
    kind = request.get("kind") or ("between" if "b" in request else "size")
    target = request.get("a")
    if kind == "size":
        return _size(shapes.shape(target))
    if kind == "between":
        return _between(shapes.shape(target), shapes.shape(request.get("b")))
    if kind == "clashes":
        return _clashes(shapes.select(target))
    if kind == "section":
        cut = _cut({"axis": request.get("axis"), "at": request.get("at")})
        return _section(shapes.shape(target), cut)
    raise RequestError("measurement kind must be size, between, clashes or section")


def direction(look: dict) -> tuple[float, float]:
    if "azimuth" in look or "elevation" in look:
        elevation = _number(look.get("elevation", 0), "elevation")
        if not -90 <= elevation <= 90:
            raise RequestError("elevation must be between -90 and 90")
        return _number(look.get("azimuth", 0), "azimuth") % 360, elevation
    angle = look.get("angle", "iso")
    if angle not in ANGLES:
        raise RequestError(f"angle must be one of {', '.join(ANGLES)}")
    return ANGLES[angle]


def camera_axes(azimuth: float, elevation: float) -> tuple[tuple, tuple]:
    a, e = math.radians(azimuth), math.radians(elevation)
    toward = (math.sin(a) * math.cos(e), -math.cos(a) * math.cos(e), math.sin(e))
    return toward, (math.cos(a), math.sin(a), 0.0)


def look_assembly(shapes: Shapes, look: dict) -> cq.Assembly:
    """Build the selected parts, cut when asked, with their colors kept."""
    targets = look.get("targets") or [look.get("output")]
    if not isinstance(targets, list) or len(targets) > MAX_PARTS:
        raise RequestError("targets must be a list of outputs or output/part paths")
    chosen = {p.path: p for target in targets for p in shapes.select(target)}
    hidden = look.get("hide") or []
    if not isinstance(hidden, list):
        raise RequestError("hide must be a list of output/part paths")
    for target in hidden:
        for part in shapes.select(target):
            chosen.pop(part.path, None)
    if not chosen:
        raise RequestError("nothing is left to show")
    cut = _cut(look["cut"]) if look.get("cut") is not None else None
    assembly = cq.Assembly(name="look")
    knife = None
    if cut is not None:
        axis, at, above = cut
        whole = bounds(cq.Compound.makeCompound([p.shape for p in chosen.values()]))
        if not whole["min"][axis] < at < whole["max"][axis]:
            raise RequestError(
                f"the cut misses the geometry, which spans {AXES[axis]} "
                f"{whole['min'][axis]:.2f} to {whole['max'][axis]:.2f}"
            )
        low = [v - 1 for v in whole["min"]]
        high = [v + 1 for v in whole["max"]]
        (low if above else high)[axis] = at
        knife = cq.Solid.makeBox(*(b - a for a, b in zip(low, high)), pnt=cq.Vector(*low))
    for index, part in enumerate(chosen.values()):
        shape = part.shape
        if knife is not None:
            shape = _common(shape, knife)
            if shape is None:
                continue
        assembly.add(shape, name=f"part_{index}", color=part.color)
    if not assembly.children:
        raise RequestError("nothing is left to show")
    return assembly


def write_failure(error: Exception) -> str:
    return str(error)[:500] or type(error).__name__
