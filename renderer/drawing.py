from __future__ import annotations

from fractions import Fraction
from math import atan2, degrees, hypot, sqrt

import cadquery as cq
from OCP.Bnd import Bnd_Box
from OCP.BRepBndLib import BRepBndLib

from renderer.faktory_design.v1 import VIEW_AXES, Arrow, Drawing, Label, Lens, Linear, Overall
from renderer.page import _GLYPHS, _ACCENT, _PAPER, _INK, render_page
from renderer.sheet import _line, _width, _wrap

_PITCH = 68


def _label(mm: float, units: str) -> str:
    if units == "mm":
        value = f"{mm:.3f}".rstrip("0").rstrip(".")
        if value == "0":
            raise ValueError("dimension below display precision")
        return value + " mm"
    inches = mm / 25.4
    whole, remainder = divmod(round(inches * 64), 64)
    if abs(whole + remainder / 64 - inches) > 1e-6:
        value = f"{inches:.4f}".rstrip("0").rstrip(".")
        if value == "0":
            raise ValueError("dimension below display precision")
    elif remainder:
        value = (f"{whole} " if whole else "") + str(Fraction(remainder, 64))
    elif whole:
        value = str(whole)
    else:
        raise ValueError("dimension below display precision")
    return value + '"'


def _text(label: str, center: float, y: float, length: float) -> str:
    advances = [{" ": 10, ".": 8, '"': 15}.get(c, 20) for c in label]
    width = sum(advances) - 6
    if width > 300:
        raise ValueError("dimension label too long")
    # Keep end labels clear of the perpendicular extension lines.
    if length > width:
        center = min(max(center, width / 2), length - width / 2)
    else:
        center = length / 2
    x = center - width / 2
    # Mask extension lines from the outer lanes behind the lettering.
    paths = [
        f'<rect x="{x - 5}" y="{y - 5}" width="{width + 10}" height="32" '
        f'fill="{_PAPER}" stroke="none"/>'
    ]
    for c, advance in zip(label, advances):
        if c != " ":
            paths.append(f'<path transform="translate({x} {y})" d="{_GLYPHS[c]}"/>')
        x += advance
    return f'<g stroke="{_INK}" stroke-width="2.8">{"".join(paths)}</g>'


def _dimension(
    label: str, start: float, end: float, origin: float, lane: float, length: float
) -> str:
    # Local X follows the measurement, with outward Y negative above/left.
    sign = -1 if lane < origin else 1
    gap = origin + 6 * sign
    tip = lane + 10 * sign
    arrow = 14 if end - start >= 36 else -14
    overhang = 0 if arrow > 0 else 24
    text = _text(label, (start + end) / 2, lane - 34 if sign < 0 else lane + 12, length)
    return (
        f'<path stroke-width="1.4" d="M{start} {gap}V{tip}M{end} {gap}V{tip}"/>'
        f'<path stroke-width="2" d="M{start-overhang} {lane}H{end+overhang}"/>'
        f'<path fill="{_ACCENT}" stroke="none" d="M{start} {lane}l{arrow} -5v10Z'
        f'M{end} {lane}l{-arrow} -5v10Z"/>{text}'
    )


def _coordinate(point: tuple[float, float, float], axis: str) -> float:
    return point["xyz".index(axis[-1])] * (-1 if axis.startswith("-") else 1)


def _silhouette(shape: cq.Shape, project_point) -> str:
    # Project front-facing triangles with consistent winding. Nonzero fill
    # combines overlapping parts but leaves through openings clear.
    vertices, triangles = shape.copy().tessellate(0.05, 0.2)
    if len(triangles) > 40_000:
        return ""
    points = [project_point(v.toTuple()) for v in vertices]
    paths = []
    for i, j, k in triangles:
        x, y = points[i]
        u, v = points[j]
        a, b = points[k]
        if (u - x) * (b - y) < (v - y) * (a - x):
            paths.append(f"M{x} {y}L{u} {v} {a} {b}Z")
    return "".join(paths)


def _arrow(start, end) -> str:
    x, y = start
    dx, dy = end[0] - x, end[1] - y
    length = hypot(dx, dy)
    if length < 8:
        raise ValueError("arrow too short in this view")
    head = min(14, length * 0.42)
    base = length - head
    body = f"M0 0H{base}M{base} {-head*.35}L{length} 0L{base} {head*.35}Z"
    return (
        f'<g transform="translate({x} {y}) rotate({degrees(atan2(dy, dx))})">'
        f'<path d="{body}" fill="{_PAPER}" stroke="{_PAPER}" stroke-width="7"/>'
        f'<path d="{body}" fill="{_ACCENT}" stroke-width="2.6"/></g>'
    )


def _detail(edges, x, y, zoom):
    # Clip visible line segments analytically; no SVG references or masks.
    paths = []
    previous = None
    for cmd, u, v in edges:
        point = ((u - x) * zoom, (v - y) * zoom)
        if cmd == "L" and previous is not None:
            a, b = previous
            dx, dy = point[0] - a, point[1] - b
            length = hypot(dx, dy)
            if length:
                dx, dy = dx / length, dy / length
                along = -(a * dx + b * dy)
                square = 98**2 - (a * dy - b * dx)**2
                if square > 0:
                    half = sqrt(square)
                    lo, hi = max(0, along - half), min(length, along + half)
                    if lo < hi:
                        paths.append(f"M{a+lo*dx:.2f},{b+lo*dy:.2f}L{a+hi*dx:.2f},{b+hi*dy:.2f}")
        previous = point
    if not paths:
        raise ValueError("lens contains no visible edges")
    return "".join(paths)


def _leaders(column, edge: float, sign: int, edges) -> str:
    parts = []
    column.sort(key=lambda item: item[:2])
    heights = [264 + 26 * (len(lines)-1) if zoom else 64 for _, _, lines, zoom in column]
    remaining = sum(heights)
    if remaining > 876:
        raise ValueError("too many annotations on one side")
    previous = 12
    for (y, x, lines, zoom), height in zip(column, heights):
        offset = 116 if zoom else 32
        row = min(max(y - offset, previous), 888 - remaining) + offset
        remaining -= height
        previous = row - offset + height
        radius = 98 / zoom if zoom else 0
        start = x + sign * radius
        elbow = edge - sign * 22
        path = f"M{start} {y}L{elbow} {row}H{edge}"
        parts.append(
            f'<path d="{path}" stroke="{_PAPER}" stroke-width="5"/>'
            f'<path d="{path}" stroke="#9599a2" stroke-width="1.8"/>'
        )
        if zoom:
            center = edge + sign * 110
            detail = _detail(edges, x, y, zoom)
            parts.append(
                f'<circle cx="{x}" cy="{y}" r="{radius}" stroke-width="2"/>'
                f'<g transform="translate({center} {row})">'
                f'<circle cx="0" cy="0" r="110" fill="{_PAPER}" stroke-width="2"/>'
                f'<circle cx="0" cy="0" r="101" stroke="#4a4d55" stroke-width="1"/>'
                f'<path d="{detail}" stroke="{_INK}" stroke-width="2.4"/></g>'
            )
            parts.append(_line(f"{zoom}X", center + sign * 92 - 22, row - 110, 16, 50, _ACCENT))
        else:
            parts.append(f'<circle cx="{x}" cy="{y}" r="4" stroke="{_PAPER}" stroke-width="1.5" fill="{_ACCENT}"/>')
        for j, line in enumerate(lines):
            if zoom:
                tx = center - _width(line, 19) / 2
                ty = row + 122 + j * 26
            else:
                tx = edge + 12 if sign > 0 else edge - 12 - _width(line, 19)
                ty = row - 10 + (2*j + 1 - len(lines)) * 13
            parts.append(_line(line, tx, ty, 19, 240, weight=2.5))
    return "".join(parts)


def render_drawing(drawing: Drawing, shape: cq.Shape, paths: list[str]) -> str:
    return render_page(render_figure(drawing, shape, paths))


def render_figure(drawing: Drawing, shape: cq.Shape, paths: list[str]) -> str:
    # CadQuery's makeSVGedge emits absolute Mx,y and Lx,y commands.
    edges = []
    for path in paths:
        for command in path.split():
            if command[0] not in "ML":
                raise ValueError("unexpected projection command")
            x, y = map(float, command[1:].split(","))
            edges.append((command[0], x, y))

    axes = VIEW_AXES.get(drawing.view)

    def plane(point):
        if axes:
            return tuple(_coordinate(point, axis) for axis in axes)
        # The isometric HLR camera looks from (1,-1,1), right along (1,1,0).
        x, y, z = point
        return (x + y) / sqrt(2), (-x + y + 2*z) / sqrt(6)

    if axes:
        # A previous assembly export can leave a triangulation on a shared part.
        box = Bnd_Box()
        BRepBndLib.AddOptimal_s(shape.wrapped, box, False, False)
        bounds = cq.BoundBox(box)
        corners = (
            (bounds.xmin, bounds.ymin, bounds.zmin),
            (bounds.xmax, bounds.ymax, bounds.zmax),
        )
        limits = [sorted(_coordinate(c, axis) for c in corners) for axis in axes]
    else:
        limits = [(min(e[i] for e in edges), max(e[i] for e in edges)) for i in (1, 2)]
    spans = [hi - lo for lo, hi in limits]
    groups = [
        [d for d in drawing.dimensions if d.axis == axis[-1]] for axis in (axes or ())
    ]
    columns = ([], [])
    arrows = []
    points = []
    for note in drawing.annotations:
        if isinstance(note, Label):
            x, y = plane(note.anchor)
            lines = _wrap(note.text, 240, 19)
            if len(lines) > 2:
                raise ValueError("label exceeds two lines")
            side = int(x >= sum(limits[0]) / 2)
            columns[side].append((x, y, lines, note.zoom if isinstance(note, Lens) else None))
            points.append((x, y))
        else:
            assert isinstance(note, Arrow)
            endpoints = plane(note.start), plane(note.end)
            arrows.append(endpoints)
            points.extend(endpoints)
    margins = [
        max((256 if zoom else _width(line, 19) + 36 for _, _, lines, zoom in col for line in lines), default=0)
        for col in columns
    ]
    # Fit off-part arrow endpoints without changing the extents used by Overall.
    frame = [
        (min([lo] + [p[i] for p in points]), max([hi] + [p[i] for p in points]))
        for i, (lo, hi) in enumerate(limits)
    ]
    # Alternate sides, placing the longest measurement outermost above/left.
    horizontal, vertical = map(len, groups) if groups else (0, 0)
    scale = min(
        (1080 - sum(margins) - vertical * _PITCH) / (frame[0][1] - frame[0][0]),
        (780 - horizontal * _PITCH) / (frame[1][1] - frame[1][0]),
    )
    width, height = [span * scale for span in spans]
    left = (1200 + margins[0] - margins[1] + vertical % 2 * _PITCH) / 2
    left += (limits[0][0] - sum(frame[0])/2) * scale
    top = (900 + horizontal % 2 * _PITCH) / 2
    top += (sum(frame[1])/2 - limits[1][1]) * scale

    def project(x: float, y: float) -> tuple[float, float]:
        return (
            round(left + (x - limits[0][0]) * scale, 3),
            round(top + (limits[1][1] - y) * scale, 3),
        )

    outline = []
    projected = []
    for command, u, v in edges:
        x, y = project(u, v)
        projected.append((command, x, y))
        outline.append(f"{command}{x},{y}")
    fill = _silhouette(shape, lambda p: project(*plane(p)))
    svg = [
        f'<path fill="#24262b" d="{fill}"/>',
        f'<g fill="none" stroke="{_ACCENT}" stroke-linejoin="round" stroke-linecap="round">',
        f'<path stroke="{_INK}" stroke-width="2.6" d="{"".join(outline)}"/>',
    ]
    for col, edge, sign in zip(columns, (margins[0], 1200 - margins[1]), (-1, 1)):
        anchors = [(py, px, lines, zoom) for x, y, lines, zoom in col for px, py in [project(x, y)]]
        svg.append(_leaders(anchors, edge, sign, projected))
    for start, end in arrows:
        svg.append(_arrow(project(*start), project(*end)))
    for i, dimensions in enumerate(groups):
        lo, hi = limits[i]
        length, cross = (height, width) if i else (width, height)
        transform = (
            f"translate({left} {top + height}) rotate(-90)"
            if i else f"translate({left} {top})"
        )
        svg.append(f'<g transform="{transform}">')
        measures = []
        for dim in dimensions:
            if isinstance(dim, Overall):
                a, b = lo, hi
                anchor = None
            else:
                assert isinstance(dim, Linear)
                a, b = sorted(_coordinate(p, axes[i]) for p in (dim.start, dim.end))
                other = _coordinate(dim.start, axes[1 - i])
                anchor = (other - limits[0][0] if i else limits[1][1] - other) * scale
                if a < lo - 1e-6 or b > hi + 1e-6 or not -1e-5 <= anchor <= cross + 1e-5:
                    raise ValueError("anchor outside projected bounds")
            measures.append((a, b, anchor))
        measures.sort(key=lambda m: m[1] - m[0], reverse=True)
        for j, (a, b, anchor) in enumerate(measures):
            side = j % 2
            rank = (len(measures) - j - 1) // 2
            edge = cross if side else 0
            lane = edge + (1 if side else -1) * (40 + rank * _PITCH)
            svg.append(
                _dimension(
                    _label(b - a, drawing.units),
                    (a - lo) * scale,
                    (b - lo) * scale,
                    edge if anchor is None else anchor,
                    lane,
                    length,
                )
            )
        svg.append("</g>")
    return "".join(svg) + "</g>"
