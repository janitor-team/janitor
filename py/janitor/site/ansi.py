#!/usr/bin/python
# Copyright (C) 2026 Jelmer Vernooij <jelmer@jelmer.uk>
#
# This program is free software; you can redistribute it and/or modify
# it under the terms of the GNU General Public License as published by
# the Free Software Foundation; either version 3 of the License, or
# (at your option) any later version.
#
# This program is distributed in the hope that it will be useful,
# but WITHOUT ANY WARRANTY; without even the implied warranty of
# MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
# GNU General Public License for more details.
#
# You should have received a copy of the GNU General Public License
# along with this program.  If not, see <https://www.gnu.org/licenses/>.

"""Rendering of the terminal colors in log files."""

import re
from collections.abc import Iterable, Iterator
from dataclasses import dataclass, replace
from typing import Optional

from markupsafe import Markup, escape

_ESCAPE = re.compile(
    r"\x1b(?:\[([0-9;:]*)m"  # colors
    r"|\[[0-?]*[ -/]*[@-~]"  # other control sequences, e.g. to move the cursor
    r"|\][^\x07\x1b]*(?:\x07|\x1b\\)"  # titles and links
    r"|[ -/]*[0-~])"
)

_COLORS = {
    "black": (0, 0, 0),
    "red": (205, 0, 0),
    "green": (0, 205, 0),
    "yellow": (205, 205, 0),
    "blue": (0, 0, 238),
    "magenta": (205, 0, 205),
    "cyan": (0, 205, 205),
    "white": (229, 229, 229),
}
_COLOR_NAMES = list(_COLORS)


@dataclass(frozen=True)
class _Style:
    bold: bool = False
    color: Optional[str] = None
    background: Optional[str] = None

    def classes(self) -> str:
        ret = []
        if self.bold:
            ret.append("ansi-bold")
        if self.color:
            ret.append(f"ansi-{self.color}")
        if self.background:
            ret.append(f"ansi-bg-{self.background}")
        return " ".join(ret)


def _nearest_color(rgb: tuple[int, ...]) -> str:
    return min(
        _COLORS,
        key=lambda name: sum((a - b) ** 2 for a, b in zip(_COLORS[name], rgb)),
    )


def _extended_color(codes: list[int]) -> Optional[str]:
    """Parse the codes after 38 or 48, and remove them from the list."""
    if codes[:1] == [5] and len(codes) >= 2:
        index = codes[1]
        del codes[:2]
        if index < 16:
            return _COLOR_NAMES[index % 8]
        if index >= 232:
            return _nearest_color((8 + (index - 232) * 10,) * 3)
        index -= 16
        levels = (0, 95, 135, 175, 215, 255)
        return _nearest_color(
            (levels[index // 36 % 6], levels[index // 6 % 6], levels[index % 6])
        )
    if codes[:1] == [2] and len(codes) >= 4:
        rgb = tuple(codes[1:4])
        del codes[:4]
        return _nearest_color(rgb)
    codes.clear()
    return None


def _update_style(style: _Style, params: str) -> _Style:
    codes = [int(code or 0) for code in re.split("[;:]", params)]
    while codes:
        code = codes.pop(0)
        if code == 0:
            style = _Style()
        elif code in (1, 22):
            style = replace(style, bold=code == 1)
        elif code == 38:
            style = replace(style, color=_extended_color(codes))
        elif code == 48:
            style = replace(style, background=_extended_color(codes))
        elif code == 39:
            style = replace(style, color=None)
        elif code == 49:
            style = replace(style, background=None)
        elif 30 <= code <= 37 or 90 <= code <= 97:
            style = replace(style, color=_COLOR_NAMES[code % 10])
        elif 40 <= code <= 47 or 100 <= code <= 107:
            style = replace(style, background=_COLOR_NAMES[code % 10])
    return style


def render_ansi(lines: Iterable[str]) -> Iterator[Markup]:
    """Convert lines with terminal escape sequences to HTML.

    Colors can continue on the next line. Escape sequences that don't set colors
    are removed.
    """
    style = _Style()
    for line in lines:
        if "\x1b" not in line and style == _Style():
            yield escape(line)
            continue
        ret = Markup()
        position = 0
        for m in [*_ESCAPE.finditer(line), None]:
            text = line[position : m.start() if m else None]
            if text:
                classes = style.classes()
                ret += (
                    Markup('<span class="{}">{}</span>').format(classes, text)
                    if classes
                    else text
                )
            if m:
                position = m.end()
                if m[1] is not None:
                    style = _update_style(style, m[1])
        yield ret
