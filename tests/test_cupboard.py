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

import asyncio
import json
import re
from datetime import datetime, timedelta, timezone

import aiohttp_jinja2
import pytest
from aiohttp import ClientSession, web
from aiohttp.test_utils import make_mocked_request
from bs4 import BeautifulSoup
from fakeredis.aioredis import FakeRedis
from jinja2 import Environment
from yarl import URL

from janitor import utcnow
from janitor._site import find_dist_log_failure
from janitor.config import read_string as read_config_string
from janitor.logs import LogRetrievalError, get_log_manager
from janitor.site import (
    TEMPLATE_ENV,
    classify_result_code,
    common,
    format_duration,
    format_timestamp,
    template_loader,
    worker_link_is_global,
)
from janitor.site.common import MAX_PSQL_BIGINT, page_links
from janitor.site.cupboard import (
    create_app,
    generate_codebase,
    generate_history,
    generate_never_processed,
    handle_result_file,
    routes,
)
from janitor.site.cupboard.api import create_app as create_api_app
from janitor.site.cupboard.main import create_public_app, main_async
from janitor.site.cupboard.queue import write_queue
from janitor.site.pkg import primary_log_for_failure_stage, read_log

from .conftest import _insert_codebase, _insert_run


def _user_middleware(user):
    @web.middleware
    async def middleware(request, handler):
        request["user"] = user
        return await handler(request)

    return middleware


async def create_client(
    aiohttp_client,
    db,
    *,
    user=None,
    config="",
    publisher_url=None,
    runner_url=None,
    logfile_manager=None,
):
    config = read_config_string(config)
    app = create_app(
        config=config,
        publisher_url=publisher_url,
        runner_url=runner_url,
        differ_url=None,
        db=db,
    )
    app["external_url"] = URL("http://example.com/")
    app["logfile_manager"] = logfile_manager
    # create_app leaves the jinja globals to its caller, and the production
    # caller is py/janitor/site/cupboard/main.py.
    aiohttp_jinja2.get_env(app).globals.update(TEMPLATE_ENV)
    app.middlewares.insert(0, _user_middleware(user))
    return await aiohttp_client(app)


async def create_api_client(aiohttp_client, db, *, user, runner_url=None):
    config = read_config_string("oauth2_provider {}\n")
    app = create_api_app(
        config=config, publisher_url=None, runner_url=runner_url, db=db
    )
    app.middlewares.insert(0, _user_middleware(user))
    return await aiohttp_client(app)


async def _start_fake_runner(aiohttp_server, *, admin_workers):
    """In-process stand-in for the runner's `/admin/workers` endpoint."""

    async def handle_admin_workers(request):
        return web.json_response({"workers": admin_workers})

    app = web.Application()
    app.router.add_get("/admin/workers", handle_admin_workers)
    server = await aiohttp_server(app)
    return str(server.make_url("/"))


async def _start_fake_publisher(aiohttp_server, *, publishes):
    """In-process stand-in for the publisher's `/publish` list endpoint."""

    async def handle_publish(request):
        mp_url = request.query.get("merge_proposal_url")
        limit = request.query.get("limit")
        rows = publishes
        if mp_url is not None:
            rows = [p for p in rows if p.get("merge_proposal_url") == mp_url]
        if limit is not None:
            rows = rows[: int(limit)]
        return web.json_response({"publishes": rows})

    app = web.Application()
    app.router.add_get("/publish", handle_publish)
    server = await aiohttp_server(app)
    return str(server.make_url("/"))


def _cupboard_env():
    app = web.Application()
    app.router.add_routes(routes)
    env = Environment(loader=template_loader)
    env.globals["url_for"] = lambda name, **kwargs: app.router[name].url_for(**kwargs)
    return env


def test_render_merge_proposal():
    env = _cupboard_env()
    template = env.get_template("cupboard/merge-proposal.html")
    template.render(
        proposal={
            "url": "https://github.com/jelmer/example/pulls/1",
            "package": "zz",
        }
    )


def test_render_run():
    env = _cupboard_env()
    template = env.get_template("cupboard/run.html")
    config = read_config_string("""\
campaign {
  name: "some-fixes"
}
""")
    campaign = config.campaign[0]
    template.render(
        worker_link_is_global=worker_link_is_global,
        run={
            "start_time": utcnow(),
            "finish_time": utcnow(),
            "change_set": "some-change-set",
        },
        success_probability=0.2,
        classify_result_code=classify_result_code,
        show_debdiff=lambda: "",
        campaign=campaign,
        config=config,
        publish_blockers=dict,
        format_timestamp=format_timestamp,
        format_duration=format_duration,
    )


def test_classify_result_code_debian_validate():
    assert (
        classify_result_code("apt-repository-setup-failure", None)
        == "transient-failure"
    )
    assert (
        classify_result_code("vcs-up-to-date-check-failed", None) == "transient-failure"
    )
    assert classify_result_code("missing-dependency", None) == "bug"


def test_page_links():
    assert page_links(URL("/cupboard/history"), 1, has_next=False) == {
        "page": 1,
        "pages": [{"number": 1, "url": "/cupboard/history"}],
        "previous_url": None,
        "next_url": None,
    }
    assert page_links(URL("/cupboard/history"), 1, has_next=True) == {
        "page": 1,
        "pages": [
            {"number": 1, "url": "/cupboard/history"},
            {"number": 2, "url": "/cupboard/history?page=2"},
        ],
        "previous_url": None,
        "next_url": "/cupboard/history?page=2",
    }
    # Other query parameters are kept, and up to four earlier pages are listed.
    url = URL("/cupboard/history?campaign=foo&page=7")
    assert page_links(url, 7, has_next=True) == {
        "page": 7,
        "pages": [
            {"number": n, "url": f"/cupboard/history?campaign=foo&page={n}"}
            for n in range(3, 9)
        ],
        "previous_url": "/cupboard/history?campaign=foo&page=6",
        "next_url": "/cupboard/history?campaign=foo&page=8",
    }
    assert page_links(url, 2, has_next=False) == {
        "page": 2,
        "pages": [
            {"number": 1, "url": "/cupboard/history?campaign=foo"},
            {"number": 2, "url": "/cupboard/history?campaign=foo&page=2"},
        ],
        "previous_url": "/cupboard/history?campaign=foo",
        "next_url": None,
    }
    # When the last page is known, the first and last pages are always listed.
    url = URL("/cupboard/history?page=7")
    links = page_links(url, 7, has_next=True, last_page=20)
    assert [p["number"] for p in links["pages"]] == [
        1,
        None,
        *range(3, 12),
        None,
        20,
    ]
    assert links["pages"][-1] == {"number": 20, "url": "/cupboard/history?page=20"}
    assert links["pages"][1] == {"number": None, "url": None}
    assert [
        p["number"]
        for p in page_links(URL("/cupboard/history"), 1, False, last_page=1)["pages"]
    ] == [1]
    assert [
        p["number"]
        for p in page_links(URL("/cupboard/history"), 2, True, last_page=6)["pages"]
    ] == [1, 2, 3, 4, 5, 6]


async def test_history_pages(db):
    async with db.acquire() as conn:
        now = utcnow()
        # cb3 and cb4 finish at the same time.
        for i in range(5):
            await _insert_codebase(conn, f"cb{i}")
            await _insert_run(
                conn,
                run_id=f"run-{i}",
                codebase=f"cb{i}",
                start_time=now - timedelta(hours=4),
                finish_time=now - timedelta(hours=min(i, 3)),
            )

    async def page(number):
        url = URL("/cupboard/history").update_query(page=number)
        async with db.acquire() as conn:
            vs = await generate_history(conn, url, number, page_size=2)
        return {
            "codebases": [run["codebase"] for run in vs["history"]],
            "pages": [p["number"] for p in vs["pages"]],
            "previous_url": vs["previous_url"],
            "next_url": vs["next_url"],
        }

    assert await page(1) == {
        "codebases": ["cb0", "cb1"],
        "pages": [1, 2, 3],
        "previous_url": None,
        "next_url": "/cupboard/history?page=2",
    }
    assert await page(2) == {
        "codebases": ["cb2", "cb3"],
        "pages": [1, 2, 3],
        "previous_url": "/cupboard/history",
        "next_url": "/cupboard/history?page=3",
    }
    assert await page(3) == {
        "codebases": ["cb4"],
        "pages": [1, 2, 3],
        "previous_url": "/cupboard/history?page=2",
        "next_url": None,
    }
    # A page past the end lists the pages that exist.
    assert await page(4) == {
        "codebases": [],
        "pages": [1, 2, 3],
        "previous_url": "/cupboard/history?page=3",
        "next_url": None,
    }


async def test_history(aiohttp_client, db):
    client = await create_client(aiohttp_client, db)
    resp = await client.get("/cupboard/history")
    assert resp.status == 200


async def test_queue(aiohttp_client, db):
    client = await create_client(aiohttp_client, db)
    client.app["runner_status"] = {
        "processing": [
            {
                "queue_id": 1,
                "id": "run-id",
                "codebase": "sl",
                "campaign": "lintian-fixes",
                "estimated_duration": 120.0,
                "current_duration": 75.5,
                "start_time": "2026-11-02T18:00:00+00:00",
                "worker": "worker1",
                "worker_link": None,
                "backchannel": {},
            }
        ],
        "avoid_hosts": [],
        "rate_limit_hosts": {"salsa.debian.org": "2099-01-01T00:00:00+00:00"},
    }
    resp = await client.get("/cupboard/queue")
    assert resp.status == 200

    result = await write_queue(db, queue_status=client.app["runner_status"])
    processing = list(result["processing"])
    # The current duration depends on the clock.
    del processing[0]["current_duration"]
    assert processing == [
        {
            "queue_id": 1,
            "id": "run-id",
            "codebase": "sl",
            "campaign": "lintian-fixes",
            "estimated_duration": timedelta(seconds=120),
            "start_time": datetime(2026, 11, 2, 18, 0),
            "worker": "worker1",
            "worker_link": None,
            "backchannel": {},
        }
    ]
    assert result["active_queue_ids"] == {1}
    assert result["avoid_hosts"] == []
    assert result["rate_limit_hosts"] == {"salsa.debian.org": datetime(2099, 1, 1)}


async def test_publish_history(aiohttp_client, aiohttp_server, db):
    publisher_url = await _start_fake_publisher(aiohttp_server, publishes=[])
    client = await create_client(aiohttp_client, db, publisher_url=publisher_url)
    resp = await client.get("/cupboard/publish")
    assert resp.status == 200
    resp = await client.get("/cupboard/publish/", params={"limit": ""})
    assert resp.status == 422
    assert await resp.json() == {"limit": ["Not a valid integer."]}
    resp = await client.get(
        "/cupboard/publish/", params={"limit": str(MAX_PSQL_BIGINT + 1)}
    )
    assert resp.status == 422
    assert await resp.json() == {
        "limit": [
            "Must be greater than or equal to 0 and less than or equal to "
            f"{MAX_PSQL_BIGINT}."
        ]
    }


ADMIN_GROUP_CONFIG = 'oauth2_provider { admin_group: "admins" }\n'


@pytest.mark.parametrize("user", [None, {"email": "user@example.com", "groups": []}])
async def test_reprocess_logs_requires_admin(aiohttp_client, db, user):
    client = await create_client(
        aiohttp_client, db, user=user, config=ADMIN_GROUP_CONFIG
    )
    resp = await client.get(
        "/cupboard/reprocess-logs",
        headers={"Sec-Fetch-Mode": "navigate"},
        allow_redirects=False,
    )
    if user is None:
        assert resp.status == 302
        assert (
            resp.headers["Location"]
            == "/login?url=http://example.com/cupboard/reprocess-logs"
        )
    else:
        assert resp.status == 401
    resp = await client.get("/cupboard/reprocess-logs", allow_redirects=False)
    assert resp.status == 401


async def test_reprocess_logs_admin(aiohttp_client, db):
    client = await create_client(
        aiohttp_client,
        db,
        user={"email": "admin@example.com", "groups": ["admins"]},
        config=ADMIN_GROUP_CONFIG,
    )
    resp = await client.get("/cupboard/reprocess-logs")
    assert resp.status == 200


def test_render_changeset():
    env = _cupboard_env()
    template = env.get_template("cupboard/changeset.html")
    template.render(changeset="changeset", url=URL("https://example/com"), URL=URL)


def test_render_broken_mps():
    env = Environment(loader=template_loader)
    env.get_template("cupboard/broken-merge-proposals.html")


async def test_never_processed_handler(aiohttp_client, db):
    client = await create_client(aiohttp_client, db)
    resp = await client.get("/cupboard/never-processed?campaign=_all&page=2")
    assert resp.status == 200, await resp.text()
    resp = await client.get("/cupboard/never-processed?page=0")
    assert resp.status == 422


async def test_rejected_handler(aiohttp_client, db):
    client = await create_client(aiohttp_client, db)
    resp = await client.get("/cupboard/rejected?campaign=mycampaign&page=2")
    assert resp.status == 200, await resp.text()


async def test_never_processed_pages(db):
    async with db.acquire() as conn:
        for i in range(3):
            await _insert_codebase(conn, f"cb{i}")
            for campaign in ["lintian-fixes", "unchanged"]:
                await conn.execute(
                    "INSERT INTO candidate (codebase, campaign, command) "
                    "VALUES ($1, $2, 'true')",
                    f"cb{i}",
                    campaign,
                )
        now = utcnow()
        await _insert_run(
            conn,
            run_id="run-0",
            codebase="cb0",
            campaign="lintian-fixes",
            start_time=now - timedelta(hours=2),
            finish_time=now - timedelta(hours=1),
        )

    async def page(number, campaign=None):
        url = URL("/cupboard/never-processed").update_query(page=number)
        async with db.acquire() as conn:
            vs = await generate_never_processed(
                conn, url, number, campaign, page_size=2
            )
        return (
            [tuple(row) for row in vs["never_processed"]],
            vs["previous_url"],
            vs["next_url"],
        )

    assert await page(1) == (
        [("cb0", "unchanged"), ("cb1", "lintian-fixes")],
        None,
        "/cupboard/never-processed?page=2",
    )
    assert await page(3) == (
        [("cb2", "unchanged")],
        "/cupboard/never-processed?page=2",
        None,
    )
    assert await page(1, "lintian-fixes") == (
        [("cb1", "lintian-fixes"), ("cb2", "lintian-fixes")],
        None,
        None,
    )


async def test_rejected_pages(db):
    from janitor.site.cupboard.review import generate_rejected

    async with db.acquire() as conn:
        now = utcnow()
        for i in range(4):
            await _insert_codebase(conn, f"cb{i}")
            await _insert_run(
                conn,
                run_id=f"run-{i}",
                codebase=f"cb{i}",
                start_time=now - timedelta(hours=4),
                finish_time=now - timedelta(hours=i),
            )
            await conn.execute(
                "INSERT INTO new_result_branch (run_id, role, remote_name, "
                "base_revision, revision) VALUES ($1, 'main', 'main', 'base', $1)",
                f"run-{i}",
            )
            await conn.execute("SELECT refresh_last_run($1, 'mycampaign')", f"cb{i}")
        await conn.execute("UPDATE run SET publish_status = 'rejected'")
        # run-3 is marked rejected without anybody having reviewed it.
        for i in range(3):
            await conn.execute(
                "INSERT INTO review (run_id, comment, reviewer, verdict) "
                "VALUES ($1, $2, 'somebody', 'rejected')",
                f"run-{i}",
                f"comment {i}",
            )

    async def page(number):
        url = URL("/cupboard/rejected").update_query(page=number)
        async with db.acquire() as conn:
            vs = await generate_rejected(
                conn, None, url, number, campaign="mycampaign", page_size=2
            )
        return (
            [run["id"] for run in vs["runs"]],
            {k: [r["comment"] for r in v] for k, v in vs["reviews"].items()},
            vs["previous_url"],
            vs["next_url"],
        )

    assert await page(1) == (
        ["run-0", "run-1"],
        {"run-0": ["comment 0"], "run-1": ["comment 1"]},
        None,
        "/cupboard/rejected?page=2",
    )
    assert await page(2) == (
        ["run-2"],
        {"run-2": ["comment 2"]},
        "/cupboard/rejected",
        None,
    )


def test_render_changeset_list():
    env = Environment(loader=template_loader)
    env.get_template("cupboard/changeset-list.html")


def test_render_rejected():
    env = Environment(loader=template_loader)
    env.get_template("cupboard/rejected.html")


def test_workers():
    env = _cupboard_env()
    template = env.get_template("cupboard/workers.html")
    template.render(worker_link_is_global=worker_link_is_global)


def test_start():
    env = Environment(loader=template_loader)
    env.get_template("cupboard/start.html")


def test_reprocess_logs():
    env = Environment(loader=template_loader)
    env.get_template("cupboard/reprocess-logs.html")


def test_never_processed():
    env = Environment(loader=template_loader)
    env.get_template("cupboard/never-processed.html")


def test_result_code_index():
    env = Environment(loader=template_loader)
    env.get_template("cupboard/result-code-index.html")


def test_result_code():
    env = Environment(loader=template_loader)
    env.get_template("cupboard/result-code.html")


def test_failure_stage():
    env = Environment(loader=template_loader)
    env.get_template("cupboard/failure-stage-index.html")


def test_publish():
    env = Environment(loader=template_loader)
    env.get_template("cupboard/publish.html")


def test_run():
    env = Environment(loader=template_loader)
    env.get_template("cupboard/run.html")


async def test_run_page_log_links(aiohttp_client, aiohttp_server, db, tmp_path):
    async with db.acquire() as conn:
        await _insert_codebase(conn, "foo")
        now = utcnow()
        await _insert_run(
            conn,
            run_id="somerun",
            codebase="foo",
            start_time=now - timedelta(minutes=30),
            finish_time=now,
            result_code="worker-failure",
        )
        await conn.execute(
            "UPDATE run SET failure_stage = 'worker', "
            "logfilenames = '{codemod.log,worker.log}'"
        )

    runner_app = web.Application()

    async def _handle_unchanged(request):
        return web.json_response({"reason": "no unchanged run"}, status=404)

    async def _handle_reviews(request):
        return web.json_response({"reviews": []})

    runner_app.router.add_get("/runs/unchanged", _handle_unchanged)
    runner_app.router.add_get("/runs/{run_id}/reviews", _handle_reviews)
    runner_server = await aiohttp_server(runner_app)
    client = await create_client(
        aiohttp_client,
        db,
        logfile_manager=get_log_manager(str(tmp_path)),
        runner_url=str(runner_server.make_url("/")),
    )

    resp = await client.get("/cupboard/c/foo/somerun/")
    assert resp.status == 200
    soup = BeautifulSoup(await resp.text(), "html.parser")
    assert [
        (a["href"], a.b is not None)
        for a in soup.find_all("a", href=["worker.log", "codemod.log"])
    ] == [("worker.log", True), ("codemod.log", False)]

    # The log of a failed run is shown next to its merge command, too.
    log = tmp_path / "foo" / "somerun" / "worker.log"
    log.parent.mkdir(parents=True)
    log.write_text("worker crashed\n")
    async with db.acquire() as conn:
        await conn.execute(
            "INSERT INTO new_result_branch (run_id, role, remote_name, base_revision, "
            "revision) VALUES ('somerun', 'main', 'main', 'a', 'b')"
        )
    resp = await client.get("/cupboard/c/foo/somerun/")
    assert resp.status == 200
    soup = BeautifulSoup(await resp.text(), "html.parser")
    assert [pre.get_text() for pre in soup.select("pre#log")] == ["\nworker crashed\n"]


async def test_codebase(aiohttp_client, db):
    client = await create_client(aiohttp_client, db)
    async with db.acquire() as conn:
        await _insert_codebase(conn, "foo")
        await _insert_codebase(conn, "bar")
        await conn.execute(
            "UPDATE codebase SET branch = 'main', vcs_type = 'git', value = 20 "
            "WHERE name = 'foo'"
        )
        await conn.execute(
            "INSERT INTO named_publish_policy (name, per_branch_policy, rate_limit_bucket) "
            "VALUES ('lintian', ARRAY[ROW('main', 'propose', NULL)::branch_publish_policy], "
            "'default')"
        )
        await conn.execute(
            "INSERT INTO candidate (codebase, campaign, command, value, publish_policy) "
            "VALUES ('foo', 'lintian-fixes', 'true', 30, 'lintian')"
        )
        now = utcnow()
        await _insert_run(
            conn,
            run_id="older",
            codebase="foo",
            campaign="unchanged",
            start_time=now - timedelta(hours=2),
            finish_time=now - timedelta(hours=1),
        )
        await _insert_run(
            conn,
            run_id="newer",
            codebase="foo",
            campaign="lintian-fixes",
            start_time=now - timedelta(minutes=30),
            finish_time=now,
            result_code="nothing-to-do",
        )
        foo = await generate_codebase(conn, "foo")
        bar = await generate_codebase(conn, "bar")

    assert dict(foo["codebase"]) == {
        "name": "foo",
        "url": "https://example.com/foo.git",
        "web_url": None,
        "branch": "main",
        "subpath": None,
        "vcs_type": "git",
        "vcs_last_revision": None,
        "last_scanned": None,
        "value": 20,
        "inactive": False,
    }
    assert [dict(c) for c in foo["candidates"]] == [
        {
            "campaign": "lintian-fixes",
            "command": "true",
            "context": None,
            "value": 30,
            "success_chance": None,
            "publish_policy": "lintian",
            "per_branch_policy": [("main", "propose", None)],
            "rate_limit_bucket": "default",
        }
    ]
    assert [dict(r) for r in foo["runs"]] == [
        {
            "id": "newer",
            "campaign": "lintian-fixes",
            "finish_time": now,
            "result_code": "nothing-to-do",
            "failure_transient": None,
        },
        {
            "id": "older",
            "campaign": "unchanged",
            "finish_time": now - timedelta(hours=1),
            "result_code": "success",
            "failure_transient": None,
        },
    ]
    assert bar["candidates"] == []
    assert bar["runs"] == []

    resp = await client.get("/cupboard/c/foo/", allow_redirects=False)
    assert resp.status == 200

    resp = await client.get(
        "/cupboard/c/", params={"codebase": "foo"}, allow_redirects=False
    )
    assert resp.status == 302
    assert resp.headers["Location"] == "/cupboard/c/foo/"


async def test_codebase_unknown_returns_404(aiohttp_client, db):
    client = await create_client(aiohttp_client, db)
    resp = await client.get("/cupboard/c/nonexistent/", allow_redirects=False)
    assert resp.status == 404

    resp = await client.get("/cupboard/c/", allow_redirects=False)
    assert resp.status == 404


_CAMPAIGN_CONFIG = """\
campaign {
  name: "lintian-fixes"
  command: "lintian-brush"
  branch_name: "lintian-fixes"
  debian_build {
    base_distribution: "unstable"
    build_distribution: "lintian-fixes"
    extra_build_distribution: "experimental"
    build_suffix: "jan+lint"
  }
  merge_proposal {
    value_threshold: 10
    label: "janitor"
  }
  bugtracker {
    kind: debian
    url: "https://bugs.debian.org/lintian-brush"
    name: "lintian-brush"
  }
}
campaign {
  name: "generic"
  generic_build {
    chroot: "bookworm"
  }
}
"""


async def test_campaign_list(aiohttp_client, db):
    client = await create_client(aiohttp_client, db, config=_CAMPAIGN_CONFIG)
    resp = await client.get("/cupboard/campaign/", allow_redirects=False)
    assert resp.status == 200


async def test_campaign(aiohttp_client, db):
    client = await create_client(aiohttp_client, db, config=_CAMPAIGN_CONFIG)
    for name in ["lintian-fixes", "generic"]:
        resp = await client.get(f"/cupboard/campaign/{name}/", allow_redirects=False)
        assert resp.status == 200


async def test_campaign_unknown_returns_404(aiohttp_client, db):
    client = await create_client(aiohttp_client, db, config=_CAMPAIGN_CONFIG)
    resp = await client.get("/cupboard/campaign/nonexistent/", allow_redirects=False)
    assert resp.status == 404


async def test_run_redirect(aiohttp_client, db):
    client = await create_client(aiohttp_client, db)
    async with db.acquire() as conn:
        await _insert_codebase(conn, "foo")
        now = utcnow()
        await _insert_run(
            conn,
            run_id="somerun",
            codebase="foo",
            start_time=now - timedelta(minutes=30),
            finish_time=now,
        )

    resp = await client.get("/cupboard/run/somerun/", allow_redirects=False)
    assert resp.status == 308
    assert resp.headers["Location"] == "/cupboard/c/foo/somerun/"


async def test_run_redirect_unknown_run_returns_404(aiohttp_client, db):
    client = await create_client(aiohttp_client, db)
    resp = await client.get("/cupboard/run/nonexistent/", allow_redirects=False)
    assert resp.status == 404


@pytest.mark.parametrize(
    "error,expected",
    [
        (FileNotFoundError("Log not found"), None),
        (LogRetrievalError("timed out"), b"timed out"),
        (PermissionError("Permission denied"), b"Permission denied"),
    ],
)
async def test_read_log(error, expected):
    class LogFileManager:
        async def get_log(self, codebase, run_id, name):
            raise error

    assert await read_log(LogFileManager(), "foo", "somerun", "worker.log") == expected


@pytest.mark.parametrize(
    "failure_stage,expected",
    [
        ("codemod", "codemod"),
        ("codemod/dist", "dist"),
        ("build", "build"),
        ("setup/clone", "worker"),
    ],
)
def test_primary_log_for_failure_stage(failure_stage, expected):
    assert primary_log_for_failure_stage(failure_stage) == expected


def test_find_dist_log_failure_reads_bytes():
    assert find_dist_log_failure(b"hello\nworld\n", 15) == (2, (1, 2), None)
    with pytest.raises(ValueError):
        find_dist_log_failure(b"\xff\n", 15)


async def test_evaluate_unknown_run_returns_404(db):
    from janitor.site.cupboard.review import generate_evaluate

    with pytest.raises(web.HTTPNotFound):
        await generate_evaluate(
            db, {}, None, None, "nonexistent", None, publisher_url=None
        )


async def _start_proposal_publisher(aiohttp_server, responses):
    """Stand-in for the publisher's proposal text calls."""

    async def handle(request):
        status, text, *content_type = responses[request.match_info["kind"]]
        assert request.query["role"] == "main"
        return web.Response(
            status=status, text=text, content_type=(content_type or ["text/plain"])[0]
        )

    app = web.Application()
    app.router.add_get("/runs/run-1/proposal-{kind}", handle)
    server = await aiohttp_server(app)
    return str(server.make_url("/"))


@pytest.mark.parametrize(
    "responses,expected",
    [
        (
            {"title": (200, "Fix <things>"), "description": (200, "Some *text*.\n")},
            '<div class="proposal-label">Merge proposal</div>'
            '<h3 class="proposal-title">Fix &lt;things&gt;</h3>'
            '<pre class="proposal-description">Some *text*.\n</pre>',
        ),
        (
            {
                "title": (200, "Fix things"),
                "description": (
                    200,
                    "Some *text*.\n\n* [a tag](https://example.com/tag)\n"
                    "* <script>x</script> [bad](javascript:alert(1))\n",
                    "text/markdown",
                ),
            },
            '<div class="proposal-label">Merge proposal</div>'
            '<h3 class="proposal-title">Fix things</h3>'
            '<div class="proposal-description">'
            "<p>Some <em>text</em>.</p>"
            '<ul><li><a href="https://example.com/tag">a tag</a></li>'
            "<li>&lt;script&gt;x&lt;/script&gt; [bad](javascript:alert(1))</li></ul>"
            "</div>",
        ),
        ({"title": (404, "{}"), "description": (404, "{}")}, None),
        ({"title": (422, "{}"), "description": (422, "{}")}, None),
        (
            {"title": (200, "Fix things"), "description": (500, "broken template")},
            "Unable to show the merge proposal text: publisher returned 500 "
            "for the description: broken template",
        ),
    ],
)
async def test_evaluate_shows_proposal_text(
    aiohttp_client, aiohttp_server, db, responses, expected
):
    publisher_url = await _start_proposal_publisher(aiohttp_server, responses)
    async with db.acquire() as conn:
        await _insert_codebase(conn, "cb1")
        await _insert_run(
            conn,
            run_id="run-1",
            codebase="cb1",
            start_time=utcnow() - timedelta(hours=1),
            finish_time=utcnow(),
        )
        await conn.execute(
            "INSERT INTO new_result_branch (run_id, role, remote_name, "
            "base_revision, revision) VALUES ('run-1', 'main', 'main', NULL, NULL)"
        )
    client = await create_client(aiohttp_client, db, publisher_url=publisher_url)
    resp = await client.get("/cupboard/evaluate/run-1")
    assert resp.status == 200, await resp.text()
    proposal = BeautifulSoup(await resp.text(), "html.parser").find(id="proposal-main")
    if expected is None:
        assert proposal is None
    else:
        assert proposal is not None
        assert re.sub(r">\s+<", "><", proposal.decode_contents().strip()) == expected


ADMIN_USER = {"email": "admin@example.com", "groups": []}


async def test_workers_list_requires_admin(aiohttp_client, db):
    client = await create_api_client(aiohttp_client, db, user=None)
    resp = await client.get("/workers")
    assert resp.status == 401


async def test_workers_list_empty(aiohttp_client, aiohttp_server, db):
    runner_url = await _start_fake_runner(aiohttp_server, admin_workers=[])
    client = await create_api_client(
        aiohttp_client, db, user=ADMIN_USER, runner_url=runner_url
    )
    resp = await client.get("/workers")
    assert resp.status == 200
    assert await resp.json() == []


async def test_workers_list(aiohttp_client, aiohttp_server, db):
    runner_url = await _start_fake_runner(
        aiohttp_server,
        admin_workers=[
            {"name": "alice", "link": "https://public.example.com/", "run_count": 0},
            {"name": "bob", "link": "http://10.0.0.1/", "run_count": 0},
        ],
    )
    client = await create_api_client(
        aiohttp_client, db, user=ADMIN_USER, runner_url=runner_url
    )
    resp = await client.get("/workers")
    assert resp.status == 200
    body = await resp.json()
    assert body == [
        {"name": "alice", "link": "https://public.example.com/", "run_count": 0},
        {"name": "bob", "link": None, "run_count": 0},
    ]


async def test_workers_list_counts_runs(aiohttp_client, aiohttp_server, db):
    runner_url = await _start_fake_runner(
        aiohttp_server,
        admin_workers=[{"name": "alice", "link": None, "run_count": 1}],
    )
    client = await create_api_client(
        aiohttp_client, db, user=ADMIN_USER, runner_url=runner_url
    )
    resp = await client.get("/workers")
    assert resp.status == 200
    assert await resp.json() == [{"name": "alice", "link": None, "run_count": 1}]


async def test_workers_add_requires_admin(aiohttp_client, db):
    client = await create_api_client(aiohttp_client, db, user=None)
    resp = await client.post("/workers", data={"name": "alice"})
    assert resp.status == 401


async def test_workers_add_requires_name(aiohttp_client, db):
    client = await create_api_client(aiohttp_client, db, user=ADMIN_USER)
    resp = await client.post("/workers", data={})
    assert resp.status == 400


async def test_workers_add(aiohttp_client, db):
    client = await create_api_client(aiohttp_client, db, user=ADMIN_USER)
    resp = await client.post(
        "/workers", data={"name": "alice", "link": "https://alice.example.com/"}
    )
    assert resp.status == 201
    body = await resp.json()
    assert body["name"] == "alice"
    assert body["link"] == "https://alice.example.com/"
    assert isinstance(body["password"], str) and body["password"]

    async with db.acquire() as conn:
        row = await conn.fetchrow(
            "SELECT name, link, password FROM worker WHERE name = 'alice'"
        )
    assert row["name"] == "alice"
    assert row["link"] == "https://alice.example.com/"
    # password is stored hashed, not in plaintext
    assert row["password"] != body["password"]


async def test_workers_add_without_link(aiohttp_client, db):
    client = await create_api_client(aiohttp_client, db, user=ADMIN_USER)
    resp = await client.post("/workers", data={"name": "alice"})
    assert resp.status == 201
    body = await resp.json()
    assert body["link"] is None

    async with db.acquire() as conn:
        row = await conn.fetchrow("SELECT link FROM worker WHERE name = 'alice'")
    assert row["link"] is None


async def test_workers_add_duplicate(aiohttp_client, db):
    client = await create_api_client(aiohttp_client, db, user=ADMIN_USER)
    async with db.acquire() as conn:
        await conn.execute("INSERT INTO worker (name, password) VALUES ('alice', 'x')")
    resp = await client.post("/workers", data={"name": "alice"})
    assert resp.status == 409


async def test_workers_delete_requires_admin(aiohttp_client, db):
    client = await create_api_client(aiohttp_client, db, user=None)
    resp = await client.delete("/workers/alice")
    assert resp.status == 401


async def test_workers_delete(aiohttp_client, db):
    client = await create_api_client(aiohttp_client, db, user=ADMIN_USER)
    async with db.acquire() as conn:
        await conn.execute("INSERT INTO worker (name, password) VALUES ('alice', 'x')")
    resp = await client.delete("/workers/alice")
    assert resp.status == 200
    assert await resp.json() == {"name": "alice"}

    async with db.acquire() as conn:
        count = await conn.fetchval("SELECT count(*) FROM worker WHERE name = 'alice'")
    assert count == 0


async def test_workers_delete_unknown(aiohttp_client, db):
    client = await create_api_client(aiohttp_client, db, user=ADMIN_USER)
    resp = await client.delete("/workers/nonexistent")
    assert resp.status == 404


async def test_workers_delete_with_runs(aiohttp_client, db):
    client = await create_api_client(aiohttp_client, db, user=ADMIN_USER)
    now = utcnow()
    async with db.acquire() as conn:
        await conn.execute("INSERT INTO worker (name, password) VALUES ('alice', 'x')")
        await _insert_codebase(conn, "foo")
        await _insert_run(
            conn, run_id="run-a", codebase="foo", start_time=now, finish_time=now
        )
        await conn.execute("UPDATE run SET worker = 'alice'")
    resp = await client.delete("/workers/alice")
    assert (resp.status, await resp.text()) == (409, "worker 'alice' has runs")


async def test_history_page_query(aiohttp_client, db):
    client = await create_client(aiohttp_client, db)
    async with db.acquire() as conn:
        await _insert_codebase(conn, "foo")
        now = utcnow()
        await _insert_run(
            conn,
            run_id="somerun",
            codebase="foo",
            start_time=now - timedelta(minutes=30),
            finish_time=now,
        )

    resp = await client.get("/cupboard/history")
    assert resp.status == 200
    assert "somerun" in await resp.text()

    resp = await client.get("/cupboard/history?page=2")
    assert resp.status == 200
    assert "somerun" not in await resp.text()

    for path in ["/cupboard/history", "/cupboard/queue"]:
        for page in ["0", "-1", "x"]:
            resp = await client.get(f"{path}?page={page}")
            assert resp.status == 422, f"{path}?page={page}"


async def test_write_history_shapes_publisher_rows_for_the_template(aiohttp_server):
    from janitor.site.cupboard.publish import write_history

    publishes = [
        {
            "id": "p-recent",
            "timestamp": "2026-02-01T12:00:00+00:00",
            "codebase": "foo",
            "codebase_web_url": "https://browse.invalid/foo",
            "branch_name": "fix-1",
            "mode": "propose",
            "merge_proposal_url": "https://forge.invalid/foo/pulls/1",
            "result_code": "success",
            "description": "ok",
            "revision": "rev-1",
            "requester": None,
        },
        {
            "id": "p-older",
            "timestamp": "2026-01-01T12:00:00+00:00",
            "codebase": "foo",
            "codebase_web_url": "https://browse.invalid/foo",
            "branch_name": None,
            "mode": "push",
            "merge_proposal_url": None,
            "result_code": "publish-failed",
            "description": None,
            "revision": "rev-0",
            "requester": None,
        },
    ]
    publisher_url = await _start_fake_publisher(aiohttp_server, publishes=publishes)

    async with ClientSession() as client:
        result = await write_history(client, publisher_url, limit=100)

    expected_rows = [
        (
            "p-recent",
            datetime(2026, 2, 1, 12, 0, tzinfo=timezone.utc),
            "fix-1",
            "propose",
            "https://forge.invalid/foo/pulls/1",
            "success",
            "ok",
            "https://browse.invalid/foo",
            "foo",
        ),
        (
            "p-older",
            datetime(2026, 1, 1, 12, 0, tzinfo=timezone.utc),
            None,
            "push",
            None,
            "publish-failed",
            None,
            "https://browse.invalid/foo",
            "foo",
        ),
    ]
    assert result == {"count": 100, "history": expected_rows}


async def test_write_history_passes_limit_through_to_publisher(aiohttp_server):
    from janitor.site.cupboard.publish import write_history

    captured = {}

    async def handle_publish(request):
        captured["limit"] = request.query.get("limit")
        return web.json_response({"publishes": []})

    app = web.Application()
    app.router.add_get("/publish", handle_publish)
    server = await aiohttp_server(app)

    async with ClientSession() as client:
        result = await write_history(client, str(server.make_url("/")), limit=7)

    assert captured == {"limit": "7"}
    assert result == {"count": 7, "history": []}


async def _start_fake_reprocess_runner(aiohttp_server, *, status=200, response):
    """In-process stand-in for the runner's reprocess-logs endpoints."""
    received = []

    async def handle(request):
        received.append((request.path, await request.json()))
        return web.json_response(response, status=status)

    app = web.Application()
    app.router.add_post("/runs/{run_id}/reprocess-logs", handle)
    app.router.add_post("/admin/runs/reprocess-logs", handle)
    server = await aiohttp_server(app)
    return str(server.make_url("/")), received


async def test_run_reprocess_logs(aiohttp_client, aiohttp_server, db):
    result = {
        "changed": True,
        "result_code": "build-failed",
        "description": "Build failed",
        "failure_details": None,
    }
    runner_url, received = await _start_fake_reprocess_runner(
        aiohttp_server, response=result
    )
    client = await create_api_client(
        aiohttp_client, db, user=None, runner_url=runner_url
    )
    resp = await client.post("/run/run-1/reprocess-logs", data={"dry_run": "1"})
    assert (resp.status, await resp.json()) == (200, result)
    assert received == [
        ("/runs/run-1/reprocess-logs", {"dry_run": True, "reschedule": False})
    ]


async def test_run_reprocess_logs_passes_through_runner_error(
    aiohttp_client, aiohttp_server, db
):
    runner_url, _ = await _start_fake_reprocess_runner(
        aiohttp_server, status=404, response={"reason": "no such run: run-1"}
    )
    client = await create_api_client(
        aiohttp_client, db, user=None, runner_url=runner_url
    )
    resp = await client.post("/run/run-1/reprocess-logs")
    assert (resp.status, await resp.json()) == (404, {"reason": "no such run: run-1"})


async def test_reprocess_logs_bulk_requires_admin(aiohttp_client, db):
    client = await create_api_client(aiohttp_client, db, user=None)
    resp = await client.post("/reprocess-logs")
    assert resp.status == 401


async def test_reprocess_logs_bulk_forwards_filters(aiohttp_client, aiohttp_server, db):
    rows = [{"codebase": "foo", "campaign": "lintian-fixes", "log_id": "run-1"}]
    runner_url, received = await _start_fake_reprocess_runner(
        aiohttp_server, response=rows
    )
    client = await create_api_client(
        aiohttp_client, db, user=ADMIN_USER, runner_url=runner_url
    )
    resp = await client.post(
        "/reprocess-logs",
        data={
            "campaign": "lintian-fixes",
            "description_re": "timed out",
            "min_age": "5",
            "reschedule": "1",
        },
    )
    assert (resp.status, await resp.json()) == (200, rows)
    assert received == [
        (
            "/admin/runs/reprocess-logs",
            {
                "dry_run": False,
                "reschedule": True,
                "campaign": "lintian-fixes",
                "description_re": "timed out",
                "min_age": 5,
            },
        )
    ]


async def test_reprocess_logs_bulk_forwards_run_ids(aiohttp_client, aiohttp_server, db):
    runner_url, received = await _start_fake_reprocess_runner(
        aiohttp_server, response=[]
    )
    client = await create_api_client(
        aiohttp_client, db, user=ADMIN_USER, runner_url=runner_url
    )
    resp = await client.post(
        "/reprocess-logs",
        data=[("run_id", "a"), ("run_id", "b"), ("campaign", "lintian-fixes")],
    )
    assert resp.status == 200
    assert received == [
        (
            "/admin/runs/reprocess-logs",
            {"dry_run": False, "reschedule": False, "run_ids": ["a", "b"]},
        )
    ]


async def test_reprocess_logs_bulk_invalid_min_age(aiohttp_client, db):
    client = await create_api_client(aiohttp_client, db, user=ADMIN_USER)
    resp = await client.post("/reprocess-logs", data={"min_age": "soon"})
    assert resp.status == 400


async def test_reprocess_logs_bulk_passes_through_runner_error(
    aiohttp_client, aiohttp_server, db
):
    error = {"error": "Invalid regex: parentheses () not balanced"}
    runner_url, _ = await _start_fake_reprocess_runner(
        aiohttp_server, status=400, response=error
    )
    client = await create_api_client(
        aiohttp_client, db, user=ADMIN_USER, runner_url=runner_url
    )
    resp = await client.post("/reprocess-logs", data={"description_re": "("})
    assert (resp.status, await resp.json()) == (400, error)


async def test_result_file_unreadable_log_returns_502(tmp_path):
    log = tmp_path / "pkg" / "run-id" / "build.log"
    log.parent.mkdir(parents=True)
    log.write_text("log")
    log.chmod(0)
    app = web.Application()
    app["logfile_manager"] = get_log_manager(str(tmp_path))
    request = make_mocked_request(
        "GET",
        "/",
        app=app,
        match_info={"codebase": "pkg", "run_id": "run-id", "filename": "build.log"},
    )
    with pytest.raises(web.HTTPBadGateway) as e:
        await handle_result_file(request)
    assert str(e.value.__cause__) == "Unable to read build.log"


async def test_result_file_log_page(aiohttp_client, db, tmp_path):
    log = tmp_path / "pkg" / "run-id" / "build.log"
    log.parent.mkdir(parents=True)
    log.write_text("first\nsecond\n")
    client = await create_client(
        aiohttp_client, db, logfile_manager=get_log_manager(str(tmp_path))
    )
    resp = await client.get(
        "/cupboard/c/pkg/run-id/build.log", headers={"Accept": "text/html"}
    )
    assert resp.status == 200
    assert resp.content_type == "text/html"
    soup = BeautifulSoup(await resp.text(), "html.parser")
    assert [pre.get_text() for pre in soup.select("#log pre")] == ["first\nsecond\n"]
    assert soup.select("#log a")[0]["href"] == "/cupboard/c/pkg/run-id/"
    resp = await client.get(
        "/cupboard/c/pkg/run-id/build.log", headers={"Accept": "text/plain"}
    )
    assert resp.status == 200
    assert resp.content_type == "text/plain"
    assert await resp.text() == "first\nsecond\n"


async def test_result_file_log_page_size_limit(
    aiohttp_client, db, tmp_path, monkeypatch
):
    monkeypatch.setattr(common, "MAX_LOG_PAGE_SIZE", 10)
    for run_id, text in [("run-small", "123456789\n"), ("run-big", "1234567890\n")]:
        log = tmp_path / "pkg" / run_id / "build.log"
        log.parent.mkdir(parents=True)
        log.write_text(text)
    client = await create_client(
        aiohttp_client, db, logfile_manager=get_log_manager(str(tmp_path))
    )
    resp = await client.get(
        "/cupboard/c/pkg/run-small/build.log", headers={"Accept": "text/html"}
    )
    assert resp.status == 200
    assert resp.content_type == "text/html"
    resp = await client.get(
        "/cupboard/c/pkg/run-big/build.log", headers={"Accept": "text/html"}
    )
    assert resp.status == 200
    assert resp.content_type == "text/plain"
    assert await resp.text() == "1234567890\n"
    assert await resp.text() == "1234567890\n"


async def test_api_swagger_documents_all_routes(aiohttp_client, db):
    client = await create_api_client(aiohttp_client, db, user=None)
    resp = await client.get("/swagger.json")
    assert resp.status == 200
    spec = await resp.json()
    documented = {}
    for path, ops in spec["paths"].items():
        for method, op in ops.items():
            if method == "head" or not op["responses"]:
                continue
            documented[(path, method)] = {
                p["name"] for p in op["parameters"] if p["in"] == "path"
            }
    assert documented == {
        (route.resource.canonical, route.method.lower()): set(
            re.findall(r"\{(\w+)\}", route.resource.canonical)
        )
        for route in client.app.router.routes()
        if route.method != "HEAD" and not (route.name or "").startswith("swagger.")
    }


@pytest.mark.parametrize("setting", ["campaign", "artifact_location", "redis_location"])
async def test_main_without_setting(tmp_path, setting):
    lines = {
        "campaign": 'campaign { name: "lintian-fixes" }',
        "artifact_location": f'artifact_location: "{tmp_path}"',
        "redis_location": 'redis_location: "redis://localhost"',
    }
    del lines[setting]
    path = tmp_path / "janitor.conf"
    path.write_text("\n".join(lines.values()))
    with pytest.raises(SystemExit) as e:
        await main_async(["--config", str(path)])
    assert e.value.code == f"{path} has no {setting}"


async def create_service_client(aiohttp_client, postgresql, tmp_path, redis=None):
    config = read_config_string(f"""\
campaign {{ name: "lintian-fixes" }}
artifact_location: "{tmp_path}"
database_location: "{postgresql.url()}"
oauth2_provider {{ base_url: "https://login.example/" }}
""")
    app = create_public_app(
        config,
        publisher_url="http://localhost:9912/",
        runner_url="http://localhost:9911/",
        differ_url="http://localhost:9920/",
        external_url="https://example.com/",
        redis=redis or FakeRedis(),
    )
    return await aiohttp_client(app)


async def test_service_shares_site_sessions(
    aiohttp_client, postgresql_factory, tmp_path
):
    with postgresql_factory() as postgresql:
        client = await create_service_client(aiohttp_client, postgresql, tmp_path)
        async with client.app["pool"].acquire() as conn:
            await conn.execute(
                "INSERT INTO site_session (id, userinfo) VALUES ($1, $2)",
                "some-session",
                {"name": "Alice", "groups": []},
            )
        got = []
        for cookies in [{}, {"session_id": "some-session"}]:
            resp = await client.get("/cupboard/reprocess-logs", cookies=cookies)
            got.append(resp.status)
            client.session.cookie_jar.clear()
        assert got == [401, 200]
        resp = await client.get(
            "/cupboard/reprocess-logs",
            headers={"Sec-Fetch-Mode": "navigate"},
            allow_redirects=False,
        )
        assert (resp.status, resp.headers["Location"]) == (
            302,
            "/login?url=https://example.com/cupboard/reprocess-logs",
        )
        await client.close()


async def test_service_follows_runner_status(
    aiohttp_client, postgresql_factory, tmp_path
):
    redis = FakeRedis()
    with postgresql_factory() as postgresql:
        client = await create_service_client(
            aiohttp_client, postgresql, tmp_path, redis
        )
        link = "http://192.168.1.5:8080/"
        status = {"processing": [{"worker_link": link}]}
        for _ in range(100):
            if await redis.publish("queue", json.dumps(status)):
                break
            await asyncio.sleep(0.01)
        for _ in range(100):
            if client.app["runner_status"]:
                break
            await asyncio.sleep(0.01)
        assert client.app["runner_status"] == {"processing": [{"worker_link": None}]}
        await client.close()
