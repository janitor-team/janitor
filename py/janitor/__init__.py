#!/usr/bin/python
# Copyright (C) 2018 Jelmer Vernooij <jelmer@jelmer.uk>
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


import shlex
from datetime import datetime, timezone
from urllib.request import build_opener, install_opener

from breezy.transport import http as _mod_http
from breezy.transport.http import urllib as _mod_urllib

from ._common import get_core_schema as get_core_schema
from ._common import get_debian_schema as get_debian_schema

__version__ = (0, 1, 0)
version_string = ".".join(map(str, __version__))


def utcnow() -> datetime:
    """Return the current UTC time as a naive datetime, like the timestamp columns."""
    return datetime.now(timezone.utc).replace(tzinfo=None)


def set_user_agent(user_agent):
    if user_agent is None:
        user_agent = f"janitor/{version_string}"
    _mod_http.default_user_agent = lambda: user_agent
    _mod_urllib.AbstractHTTPHandler._default_headers["User-agent"] = user_agent
    opener = build_opener()
    opener.addheaders = [("User-agent", user_agent)]
    install_opener(opener)


CAMPAIGN_REGEX = "[a-z0-9-]+"
CODEBASE_REGEX = "[a-z0-9][a-z0-9+.-]+"
RUN_ID_REGEX = "[a-zA-Z0-9_-]+"
PUBLISH_ID_REGEX = "[a-zA-Z0-9_-]+"
CHANGE_SET_REGEX = "[a-zA-Z0-9_-]+"
FILENAME_REGEX = r"(?!\.\.?(?:/|$))[^/%\x00-\x1f\x7f]+"


def splitout_env(command):
    args = shlex.split(command)
    env = {}
    while len(args) > 0 and "=" in args[0]:
        (key, value) = args.pop(0).split("=", 1)
        env[key] = value
    return env, shlex.join(args)
