#!/usr/bin/python
# Copyright (C) 2020 Jelmer Vernooij <jelmer@jelmer.uk>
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

import json

import pytest
from aiohttp import web
from aiohttp.test_utils import unused_port
from breezy import controldir, urlutils
from breezy.bzr import BzrProber
from breezy.git import LocalGitProber
from breezy.tests import TestCaseWithTransport
from breezy.transport import Transport

from janitor.vcs import (
    BranchOpenFailure,
    LocalBzrVcsManager,
    RemoteBzrVcsManager,
    RemoteGitVcsManager,
    RevisionInfoUnavailable,
    get_run_diff,
    get_vcs_managers,
    is_alioth_url,
    is_authenticated_url,
    open_branch_ext,
)


class GetRunDiffsTests(TestCaseWithTransport):
    def test_diff(self):
        vcs_manager = LocalBzrVcsManager(".")
        self.make_repository("pkg", shared=True)
        branch = controldir.ControlDir.create_branch_convenience(
            "pkg/trunk", force_new_repo=False
        )
        tree = branch.controldir.open_workingtree()
        self.build_tree_contents(
            [
                (
                    "pkg/trunk/a",
                    """\
File a
""",
                )
            ]
        )
        tree.add("a")
        old_revid = tree.commit("base")

        self.build_tree_contents(
            [
                (
                    "pkg/trunk/a",
                    """\
File a
File b
""",
                )
            ]
        )
        new_revid = tree.commit("actual")

        class Run:
            codebase = "pkg"
            main_branch_revision = old_revid
            revision = new_revid
            result_branches = [("main", "", old_revid, new_revid)]

        lines = get_run_diff(vcs_manager, Run(), "main").splitlines()
        self.assertEqual(b"=== modified file 'a'", lines[0])
        self.assertEqual(b"@@ -1,1 +1,2 @@", lines[3])
        self.assertEqual(b" File a", lines[4])
        self.assertEqual(b"+File b", lines[5])
        self.assertEqual(b"", lines[6])


class OpenBranchExtTests(TestCaseWithTransport):
    def test_probers(self):
        self.make_branch("branch")
        url = urlutils.local_path_to_url("branch")
        open_branch_ext(url, probers=[BzrProber])
        self.assertRaises(
            BranchOpenFailure, open_branch_ext, url, probers=[LocalGitProber]
        )

    def test_possible_transports(self):
        self.make_branch("branch")
        possible_transports: list[Transport] = []
        branch = open_branch_ext(
            urlutils.local_path_to_url("branch"),
            possible_transports=possible_transports,
        )
        self.assertEqual([branch.user_url], [t.base for t in possible_transports])


def test_authenticated():
    assert is_authenticated_url("git+ssh://git@github.com/jelmer/janitor")
    assert is_authenticated_url("bzr+ssh://git@github.com/jelmer/janitor")


def test_not_authenticated():
    assert not is_authenticated_url("https://github.com/jelmer/janitor")
    assert not is_authenticated_url("git://github.com/jelmer/janitor")


def test_is_alioth_url():
    assert is_alioth_url("https://svn.debian.org/svn/blah")
    assert is_alioth_url("git+ssh://git.debian.org/blah")
    assert is_alioth_url("https://git.debian.org/blah")
    assert is_alioth_url("http://alioth.debian.org/blah")
    assert not is_alioth_url("https://salsa.debian.org/blah")


def test_get_vcs_managers():
    assert {
        "bzr": RemoteBzrVcsManager("https://example.com/bzr/"),
        "git": RemoteGitVcsManager("https://example.com/git/"),
    } == get_vcs_managers("https://example.com/")
    assert {"git": RemoteGitVcsManager("https://example.com/git/")} == get_vcs_managers(
        "git=https://example.com/git/"
    )
    assert {
        "bzr": RemoteBzrVcsManager("https://example.com/bzr"),
        "git": RemoteGitVcsManager("https://example.com/git/"),
    } == get_vcs_managers("git=https://example.com/git/,bzr=https://example.com/bzr")


SHA = "2282dc9d1e5e2c0b95c1a8e1f1e6a5f2b3c4d5e6"
OLD_REVID = b"git-v1:9a3f5c1e7b2d4f6a8c0e1b3d5f7a9c2e4b6d8f0a"
NEW_REVID = f"git-v1:{SHA}".encode()

# One revision as each store sends it.
GIT_REVISION = {
    "commit-id": SHA,
    "revision-id": f"git-v1:{SHA}",
    "link": f"/git/foo/commit/{SHA}/",
    "message": "Add a thing\n",
}
BZR_REVISION = {
    "revision-id": "jane@example.com-20250101000000-abcdef",
    "message": "Add a bzr thing\n",
    "committer": "Jane <jane@example.com>",
    "timestamp": "1735689600.0",
}


async def start_vcs_store(aiohttp_server, status, body):
    """Start a VCS store that answers revision-info with `status` and `body`.

    Diff requests get an empty diff.
    """

    async def revision_info(request):
        return web.Response(status=status, text=body, content_type="application/json")

    async def diff(request):
        return web.Response(body=b"", content_type="text/x-diff")

    app = web.Application()
    app.router.add_get("/{codebase}/revision-info", revision_info)
    app.router.add_get("/{codebase}/diff", diff)
    server = await aiohttp_server(app)
    return str(server.make_url("/"))


@pytest.mark.parametrize(
    "manager_class,revision,expected",
    [
        (
            RemoteGitVcsManager,
            GIT_REVISION,
            {
                "commit_id": SHA.encode(),
                "revision_id": f"git-v1:{SHA}".encode(),
                "message": "Add a thing\n",
                "link": f"/git/foo/commit/{SHA}/",
            },
        ),
        (
            RemoteBzrVcsManager,
            BZR_REVISION,
            {
                "commit_id": None,
                "revision_id": b"jane@example.com-20250101000000-abcdef",
                "message": "Add a bzr thing\n",
                "link": None,
            },
        ),
    ],
)
async def test_get_revision_info(aiohttp_server, manager_class, revision, expected):
    url = await start_vcs_store(aiohttp_server, 200, json.dumps([revision]))
    infos = await manager_class(url).get_revision_info("foo", OLD_REVID, NEW_REVID)
    assert [
        {
            "commit_id": info.commit_id,
            "revision_id": info.revision_id,
            "message": info.message,
            "link": info.link,
        }
        for info in infos
    ] == [expected]


@pytest.mark.parametrize("manager_class", [RemoteGitVcsManager, RemoteBzrVcsManager])
@pytest.mark.parametrize(
    "status,body",
    [(404, ""), (500, "[]"), (200, "<html>"), (200, '{"revisions": []}')],
)
async def test_get_revision_info_unavailable(
    aiohttp_server, manager_class, status, body
):
    url = await start_vcs_store(aiohttp_server, status, body)
    with pytest.raises(RevisionInfoUnavailable):
        await manager_class(url).get_revision_info("foo", OLD_REVID, NEW_REVID)


@pytest.mark.parametrize("manager_class", [RemoteGitVcsManager, RemoteBzrVcsManager])
async def test_get_revision_info_store_down(manager_class):
    manager = manager_class(f"http://127.0.0.1:{unused_port()}/")
    with pytest.raises(RevisionInfoUnavailable, match="Connection refused"):
        await manager.get_revision_info("foo", OLD_REVID, NEW_REVID)
