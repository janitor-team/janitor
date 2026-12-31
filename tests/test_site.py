#!/usr/bin/python
# Copyright (C) 2019 Jelmer Vernooij <jelmer@jelmer.uk>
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

from datetime import datetime, timedelta
from unittest.mock import MagicMock

from yarl import URL

from janitor.site import (
    DebdiffRetrievalError,
    format_debdiff_error,
    format_duration,
    format_timestamp,
    update_vars_from_request,
)


def test_duration():
    assert "10s" == format_duration(timedelta(seconds=10))
    assert "1m10s" == format_duration(timedelta(seconds=70))
    assert "1h0m" == format_duration(timedelta(hours=1))
    assert "1d1h" == format_duration(timedelta(days=1, hours=1))
    assert "2w1d" == format_duration(timedelta(weeks=2, days=1))


def test_timestamp():
    assert "2022-10-01T11:10" == format_timestamp(datetime(2022, 10, 1, 11, 10, 22))


def test_format_debdiff_error():
    error = DebdiffRetrievalError("dpkg-deb -c a<b>.deb failed")
    assert (
        format_debdiff_error(error)
        == "Error retrieving debdiff: dpkg-deb -c a&lt;b&gt;.deb failed"
    )


def _make_request(
    external_url=None,
    git_url=None,
    internal_git_url=None,
    bzr_url=None,
    request_url="https://example.com/some/path",
):
    app_data = {
        "external_url": external_url,
        "git_url": git_url,
        "internal_git_url": internal_git_url,
        "bzr_url": bzr_url,
        "config": MagicMock(campaign=[]),
    }
    app = MagicMock()
    app.__getitem__.side_effect = app_data.__getitem__
    app.__contains__.side_effect = app_data.__contains__
    app.get.side_effect = app_data.get
    request = MagicMock()
    request.__getitem__.side_effect = {"user": None}.__getitem__
    request.rel_url = URL(request_url).relative()
    request.url = URL(request_url)
    request.app = app
    request.config_dict = app
    return request


def test_update_vars_from_request_manager_urls_include_vcs_prefix():
    # Regression test for #1253: the VCS manager base URLs supplied to the
    # template context must produce repository URLs that keep the "/git/" and
    # "/bzr/" path prefix, not drop them via Url::join replacing the last
    # segment.
    vs: dict = {}
    update_vars_from_request(vs, _make_request())
    assert (
        vs["git_vcs_manager"].get_repository_url("mycb")
        == "https://example.com/git/mycb"
    )
    assert (
        vs["bzr_vcs_manager"].get_repository_url("mycb")
        == "https://example.com/bzr/mycb"
    )


def test_update_vars_from_request_uses_external_url():
    vs: dict = {}
    update_vars_from_request(
        vs, _make_request(external_url=URL("https://public.example.org/"))
    )
    assert (
        vs["git_vcs_manager"].get_repository_url("mycb")
        == "https://public.example.org/git/mycb"
    )
    assert (
        vs["bzr_vcs_manager"].get_repository_url("mycb")
        == "https://public.example.org/bzr/mycb"
    )


def test_update_vars_from_request_uses_git_url():
    vs: dict = {}
    update_vars_from_request(
        vs,
        _make_request(
            external_url=URL("https://public.example.org/"),
            git_url="https://git.example.org",
        ),
    )
    assert (
        vs["git_vcs_manager"].get_repository_url("mycb")
        == "https://git.example.org/mycb"
    )
    assert (
        vs["bzr_vcs_manager"].get_repository_url("mycb")
        == "https://public.example.org/bzr/mycb"
    )


def test_update_vars_from_request_uses_bzr_url():
    vs: dict = {}
    update_vars_from_request(
        vs,
        _make_request(
            external_url=URL("https://public.example.org/"),
            bzr_url="https://bzr.example.org",
        ),
    )
    assert (
        vs["git_vcs_manager"].get_repository_url("mycb")
        == "https://public.example.org/git/mycb"
    )
    assert (
        vs["bzr_vcs_manager"].get_repository_url("mycb")
        == "https://bzr.example.org/mycb"
    )


def test_update_vars_from_request_reads_git_url_from_parent_app():
    subapp_data = {"config": MagicMock(campaign=[])}
    subapp = MagicMock()
    subapp.__getitem__.side_effect = subapp_data.__getitem__
    subapp.__contains__.side_effect = subapp_data.__contains__
    request = _make_request(
        external_url=URL("https://public.example.org/"),
        git_url="https://git.example.org",
    )
    request.app = subapp
    vs: dict = {}
    update_vars_from_request(vs, request)
    assert (
        vs["git_vcs_manager"].get_repository_url("mycb")
        == "https://git.example.org/mycb"
    )


def test_update_vars_from_request_public_vcs_url():
    vs: dict = {}
    update_vars_from_request(
        vs,
        _make_request(
            external_url=URL("https://public.example.org/"),
            git_url="https://git.example.org",
            internal_git_url="http://10.0.0.1:9924",
        ),
    )
    public_vcs_url = vs["public_vcs_url"]
    assert (
        public_vcs_url("http://10.0.0.1:9924/foo,branch=main")
        == "https://git.example.org/foo,branch=main"
    )
    assert public_vcs_url("https://github.com/foo/foo") == "https://github.com/foo/foo"
    assert public_vcs_url(None) is None


def test_update_vars_from_request_no_internal_git_url():
    vs: dict = {}
    update_vars_from_request(vs, _make_request())
    assert vs["public_vcs_url"]("http://10.0.0.1/foo") == "http://10.0.0.1/foo"
