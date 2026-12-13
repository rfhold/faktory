_PAPER = "#041328"
_WHITE = "#f4f8ff"
_LIME = "#e0fc4e"

# Single-stroke numerals in a 14 by 22 cell. No system fonts in the renderer.
_GLYPHS = {
    "0": "M7 0Q0 0 0 7V15Q0 22 7 22T14 15V7Q14 0 7 0Z",
    "1": "M2 5L8 0V22M2 22H14",
    "2": "M0 6Q0 0 7 0T14 6Q14 9 10 12L0 22H14",
    "3": "M0 4Q1 0 7 0T13 5Q13 10 7 10H5H7Q14 10 14 16T7 22Q1 22 0 18",
    "4": "M11 22V0L0 15H15",
    "5": "M14 0H1L0 11Q3 9 7 9Q14 9 14 15T7 22Q1 22 0 18",
    "6": "M13 4Q12 0 7 0Q0 0 0 11V15Q0 22 7 22T14 15Q14 9 7 9T0 15",
    "7": "M0 0H14L4 22",
    "8": "M7 10Q1 10 1 5T7 0T13 5T7 10Q0 10 0 16T7 22T14 16T7 10",
    "9": "M1 18Q2 22 7 22Q14 22 14 11V7Q14 0 7 0T0 7Q0 13 7 13T14 7",
    "/": "M0 23L12 -1",
    '"': "M2 0L0 7M9 0L7 7",
    "m": "M0 22V8M0 12Q4 4 7 11V22M7 12Q14 3 14 12V22",
    ".": "M1 21V22",
    " ": "",
}


def render_page(content: str, height: int = 900) -> str:
    grid = "".join(f"M{x} 0V{height}" for x in range(0, 1200, 25))
    grid += "".join(f"M0 {y}H1200" for y in range(0, height, 25))
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="1200" height="{height}" '
        f'viewBox="0 0 1200 {height}">'
        f'<rect width="1200" height="{height}" fill="{_PAPER}"/>'
        f'<path d="{grid}" stroke="#0b2037" stroke-width="0.7"/>'
        f'{content}</svg>'
    )
