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

import pytest

from janitor.site.ansi import render_ansi


@pytest.mark.parametrize(
    "line,expected",
    [
        ("plain", "plain"),
        ("a <b> & c", "a &lt;b&gt; &amp; c"),
        (
            "\x1b[32m- <cmake>\x1b[0m done",
            '<span class="ansi-green">- &lt;cmake&gt;</span> done',
        ),
        (
            "\x1b[1;38;2;255;165;0mwarn",
            '<span class="ansi-bold ansi-yellow">warn</span>',
        ),
        (
            "\x1b[37;41mERRORS!\x1b[m",
            '<span class="ansi-white ansi-bg-red">ERRORS!</span>',
        ),
        ("\x1b[38;5;196mred\x1b[39m x", '<span class="ansi-red">red</span> x'),
        ("\x1b[91mred\x1b[4m", '<span class="ansi-red">red</span>'),
        ("\x1b[2K\x1b[1Gtext\x1b(B", "text"),
        ("\x1b]8;;https://example.com/\x1b\\link\x1b]8;;\x1b\\", "link"),
        ("\x1b[38;5mtext", "text"),
    ],
)
def test_line(line, expected):
    assert [str(x) for x in render_ansi([line])] == [expected]


def test_color_continues():
    assert [str(x) for x in render_ansi(["\x1b[31mone", "two\x1b[0m", "three"])] == [
        '<span class="ansi-red">one</span>',
        '<span class="ansi-red">two</span>',
        "three",
    ]
