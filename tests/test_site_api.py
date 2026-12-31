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

import asyncio
import json
from datetime import timedelta

import aiohttp_jinja2
import pytest
from aiohttp import web
from aiohttp.test_utils import make_mocked_request
from bs4 import BeautifulSoup
from jinja2 import select_autoescape
from marshmallow import ValidationError
from yarl import URL

from janitor import utcnow
from janitor.config import read_string as read_config_string
from janitor.site import TEMPLATE_ENV, template_loader
from janitor.site.api import ScheduleRequestSchema, create_app, request_backend
from janitor.site.cupboard.api import create_app as create_cupboard_api_app

from .conftest import _insert_codebase, _insert_run, raw_head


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
    runner_url=None,
    publisher_url=None,
    differ_url=None,
    user=None,
    config="",
):
    config = read_config_string(config)
    app = web.Application()
    app["external_url"] = None
    app["git_url"] = None
    app.add_subapp(
        "/api",
        create_app(
            publisher_url=publisher_url,
            runner_url=runner_url,
            vcs_managers={},
            differ_url=differ_url,
            config=config,
            db=db,
        ),
    )
    app.add_subapp(
        "/cupboard/api",
        create_cupboard_api_app(
            config=config, publisher_url=publisher_url, runner_url=runner_url, db=db
        ),
    )
    app.middlewares.insert(0, _user_middleware(user))
    # In production the templates come from the parent apps in
    # janitor.site.simple and janitor.site.cupboard.
    aiohttp_jinja2.setup(
        app,
        loader=template_loader,
        enable_async=True,
        autoescape=select_autoescape(["html", "xml"]),
    )
    aiohttp_jinja2.get_env(app).globals.update(TEMPLATE_ENV)
    return await aiohttp_client(app)


async def test_handle_queue_forwards_limit(aiohttp_client, db):
    seen_query = {}

    runner_app = web.Application()

    async def _handle_queue(request):
        seen_query.update(request.query)
        return web.json_response([{"queue_id": 1, "codebase": "foo"}])

    runner_app.router.add_get("/queue", _handle_queue)
    runner_client = await aiohttp_client(runner_app)

    client = await create_client(
        aiohttp_client, db, runner_url=str(runner_client.make_url("/"))
    )

    resp = await client.get("/cupboard/api/queue?limit=5")
    assert resp.status == 200
    body = await resp.json()
    assert body == [{"queue_id": 1, "codebase": "foo"}]
    assert seen_query == {"limit": "5"}


async def test_handle_queue_without_limit(aiohttp_client, db):
    runner_app = web.Application()

    async def _handle_queue(request):
        assert dict(request.query) == {}
        return web.json_response([])

    runner_app.router.add_get("/queue", _handle_queue)
    runner_client = await aiohttp_client(runner_app)

    client = await create_client(
        aiohttp_client, db, runner_url=str(runner_client.make_url("/"))
    )

    resp = await client.get("/cupboard/api/queue")
    assert resp.status == 200
    assert await resp.json() == []


@pytest.mark.parametrize("limit", ["abc", "", "1.5"])
async def test_handle_queue_bad_limit(aiohttp_client, db, limit):
    runner_calls = []

    runner_app = web.Application()

    async def _handle_queue(request):
        runner_calls.append(dict(request.query))
        return web.json_response([])

    runner_app.router.add_get("/queue", _handle_queue)
    runner_client = await aiohttp_client(runner_app)

    client = await create_client(
        aiohttp_client, db, runner_url=str(runner_client.make_url("/"))
    )

    resp = await client.get("/cupboard/api/queue", params={"limit": limit})
    assert resp.status == 400
    assert await resp.text() == "limit must be an integer"
    assert runner_calls == []


async def test_active_runs_and_runner_status(aiohttp_client, db):
    def entry(run_id, link):
        return {
            "id": run_id,
            "worker": run_id,
            "worker_link": link,
            "backchannel": {"my_url": link},
        }

    no_backchannel: dict = {
        "id": "none",
        "worker": "none",
        "worker_link": None,
        "backchannel": {},
    }
    runner_app = web.Application()

    async def _handle_status(request):
        return web.json_response(
            {
                "processing": [
                    entry("public", "https://worker.example.com/"),
                    entry("private", "http://192.168.1.5:8080/"),
                    no_backchannel,
                ],
                "avoid_hosts": ["example.org"],
                "rate_limit_hosts": {},
            }
        )

    runner_app.router.add_get("/status", _handle_status)
    runner_client = await aiohttp_client(runner_app)

    client = await create_client(
        aiohttp_client, db, runner_url=str(runner_client.make_url("/"))
    )

    processing = [
        entry("public", "https://worker.example.com/"),
        entry("private", None),
        no_backchannel,
    ]

    resp = await client.get("/cupboard/api/runner/status")
    assert resp.status == 200
    assert await resp.json() == {
        "processing": processing,
        "avoid_hosts": ["example.org"],
        "rate_limit_hosts": {},
    }

    resp = await client.get("/cupboard/api/active-runs")
    assert resp.status == 200
    assert await resp.json() == processing

    resp = await client.get("/cupboard/api/active-runs/private")
    assert resp.status == 200
    assert await resp.json() == processing[1]

    resp = await client.get("/cupboard/api/active-runs/unknown")
    assert resp.status == 404
    assert await resp.json() == {}


async def test_codebase_names(aiohttp_client, db):
    async def handle_codebase_names(request):
        return web.json_response(["asciijump", "pv", "sl"])

    runner_app = web.Application()
    runner_app.router.add_get("/codebases/names", handle_codebase_names)
    runner_client = await aiohttp_client(runner_app)
    client = await create_client(
        aiohttp_client, db, runner_url=str(runner_client.make_url("/"))
    )

    resp = await client.get("/api/codebase-names")
    assert (resp.status, resp.headers["Cache-Control"], await resp.json()) == (
        200,
        "max-age=600",
        ["asciijump", "pv", "sl"],
    )


async def test_codebase_names_runner_error(aiohttp_client, db):
    async def handle_codebase_names(request):
        return web.Response(status=500, text="Database error")

    runner_app = web.Application()
    runner_app.router.add_get("/codebases/names", handle_codebase_names)
    runner_client = await aiohttp_client(runner_app)
    client = await create_client(
        aiohttp_client, db, runner_url=str(runner_client.make_url("/"))
    )

    resp = await client.get("/api/codebase-names")
    assert (resp.status, await resp.text()) == (
        502,
        "Unable to retrieve codebase names",
    )


@pytest.mark.parametrize(
    "groups,data,status",
    [
        (["users"], {}, 401),
        (["publishers"], {"mode": "push"}, 401),
        (["publishers"], {}, 202),
    ],
)
async def test_publish_needs_groups(aiohttp_client, db, groups, data, status):
    publisher_calls: list[str] = []
    publisher_app = web.Application()

    async def _handle_publish(request):
        publisher_calls.append(request.path)
        return web.json_response({}, status=202)

    publisher_app.router.add_post("/{campaign}/{codebase}/publish", _handle_publish)
    publisher_client = await aiohttp_client(publisher_app)

    client = await create_client(
        aiohttp_client,
        db,
        publisher_url=str(publisher_client.make_url("/")),
        user={"email": "alice@example.com", "groups": groups},
        config='oauth2_provider { client_id: "site" admin_group: "admins" '
        'publisher_group: "publishers" }',
    )

    resp = await client.post("/api/lintian-fixes/c/foo/publish", data=data)
    assert resp.status == status
    assert publisher_calls == (["/lintian-fixes/foo/publish"] if status == 202 else [])


async def _publisher_client(aiohttp_client, proposals, seen_paths):
    publisher_app = web.Application()

    async def _handle_list(request):
        seen_paths.append(request.path)
        return web.json_response(proposals)

    publisher_app.router.add_get("/merge-proposals", _handle_list)
    publisher_app.router.add_get("/{campaign}/merge-proposals", _handle_list)
    publisher_app.router.add_get("/c/{codebase}/merge-proposals", _handle_list)
    return await aiohttp_client(publisher_app)


async def test_merge_proposal_list_returns_publisher_body(aiohttp_client, db):
    proposals = [{"url": "https://example.com/merge/1", "status": "open"}]
    seen_paths: list[str] = []
    publisher_client = await _publisher_client(aiohttp_client, proposals, seen_paths)

    client = await create_client(
        aiohttp_client, db, publisher_url=str(publisher_client.make_url("/"))
    )

    resp = await client.get("/api/merge-proposals")
    assert resp.status == 200
    assert await resp.json() == proposals
    assert seen_paths == ["/merge-proposals"]


async def test_campaign_merge_proposal_list_returns_publisher_body(aiohttp_client, db):
    proposals = [{"url": "https://example.com/merge/2", "status": "merged"}]
    seen_paths: list[str] = []
    publisher_client = await _publisher_client(aiohttp_client, proposals, seen_paths)

    client = await create_client(
        aiohttp_client, db, publisher_url=str(publisher_client.make_url("/"))
    )

    resp = await client.get("/api/lintian-fixes/merge-proposals")
    assert resp.status == 200
    assert await resp.json() == proposals
    assert seen_paths == ["/lintian-fixes/merge-proposals"]


async def test_codebase_merge_proposal_list_returns_publisher_body(aiohttp_client, db):
    proposals = [{"url": "https://example.com/merge/3", "status": "closed"}]
    seen_paths: list[str] = []
    publisher_client = await _publisher_client(aiohttp_client, proposals, seen_paths)

    client = await create_client(
        aiohttp_client, db, publisher_url=str(publisher_client.make_url("/"))
    )

    resp = await client.get("/api/c/example/merge-proposals")
    assert resp.status == 200
    assert await resp.json() == proposals
    assert seen_paths == ["/c/example/merge-proposals"]


async def test_reschedule_passes_through_runner_error(aiohttp_client, db):
    runner_app = web.Application()

    async def _handle_schedule(request):
        return web.json_response({"reason": "Run not found"}, status=404)

    runner_app.router.add_post("/schedule", _handle_schedule)
    runner_client = await aiohttp_client(runner_app)

    client = await create_client(
        aiohttp_client,
        db,
        runner_url=str(runner_client.make_url("/")),
        user={"email": "alice@example.com", "groups": []},
    )

    resp = await client.post("/cupboard/api/run/nonexistent/reschedule")
    assert resp.status == 404
    assert await resp.json() == {"reason": "Run not found"}


async def test_reschedule_returns_runner_result(aiohttp_client, db):
    runner_app = web.Application()

    async def _handle_schedule(request):
        body = await request.json()
        assert body["run_id"] == "1"
        return web.json_response(
            {
                "codebase": "foo",
                "campaign": "mycampaign",
                "offset": 0,
                "estimated_duration_seconds": 10,
                "queue_position": 1,
                "queue_wait_time": 5,
            }
        )

    runner_app.router.add_post("/schedule", _handle_schedule)
    runner_client = await aiohttp_client(runner_app)

    client = await create_client(
        aiohttp_client,
        db,
        runner_url=str(runner_client.make_url("/")),
        user={"email": "alice@example.com", "groups": []},
    )

    resp = await client.post("/cupboard/api/run/1/reschedule")
    assert resp.status == 200
    body = await resp.json()
    assert body["codebase"] == "foo"
    assert body["campaign"] == "mycampaign"


@pytest.mark.parametrize(
    "status,body", [(200, {"id": "1"}), (404, {"reason": "No such publish"})]
)
async def test_request_backend_returns_backend_response(aiohttp_client, status, body):
    backend_app = web.Application()

    async def _handle(request):
        return web.json_response(body, status=status)

    backend_app.router.add_get("/publish/1", _handle)
    backend_client = await aiohttp_client(backend_app)

    request = make_mocked_request(
        "GET", "/", app={"http_client_session": backend_client.session}
    )
    resp = await request_backend(
        request, "GET", backend_client.make_url("/publish/1"), "publisher"
    )
    assert resp.status == status
    assert resp.content_type == "application/json"
    assert json.loads(resp.body) == body


ADMIN_CONFIG = 'oauth2_provider { client_id: "site" admin_group: "admins" }'
ADMIN_USER = {"email": "admin@example.com", "groups": ["admins"]}


async def test_merge_proposal_change_forwards_publisher_error(aiohttp_client, db):
    seen = []
    publisher_app = web.Application()

    async def _handle_change(request):
        seen.append(dict(await request.post()))
        return web.json_response({"reason": "No such merge proposal"}, status=404)

    publisher_app.router.add_post("/merge-proposal", _handle_change)
    publisher_client = await aiohttp_client(publisher_app)

    client = await create_client(
        aiohttp_client,
        db,
        publisher_url=str(publisher_client.make_url("/")),
        user=ADMIN_USER,
        config=ADMIN_CONFIG,
    )

    resp = await client.post(
        "/cupboard/api/merge-proposal",
        data={"url": "https://example.com/merge/1", "status": "closed"},
    )
    assert resp.status == 404
    assert await resp.json() == {"reason": "No such merge proposal"}
    assert seen == [{"url": "https://example.com/merge/1", "status": "closed"}]


async def test_runner_kill_forwards_runner_error(aiohttp_client, db):
    runner_app = web.Application()

    async def _handle_kill(request):
        return web.json_response({"reason": "No such current run: run-1"}, status=404)

    runner_app.router.add_post("/kill/{run_id}", _handle_kill)
    runner_client = await aiohttp_client(runner_app)

    client = await create_client(
        aiohttp_client,
        db,
        runner_url=str(runner_client.make_url("/")),
        user=ADMIN_USER,
        config=ADMIN_CONFIG,
    )

    resp = await client.post("/cupboard/api/active-runs/run-1/kill")
    assert resp.status == 404
    assert await resp.json() == {"reason": "No such current run: run-1"}


async def test_admin_action_without_oauth2_provider_is_unauthorized(aiohttp_client, db):
    client = await create_client(
        aiohttp_client, db, user={"email": "alice@example.com", "groups": []}
    )

    resp = await client.post(
        "/cupboard/api/merge-proposal",
        data={"url": "https://example.com/merge/1", "status": "closed"},
    )
    assert resp.status == 401


async def test_review_without_oauth2_provider_is_not_qa_review(aiohttp_client, db):
    async with db.acquire() as conn:
        await _insert_codebase(conn, "foo")
        now = utcnow()
        await _insert_run(
            conn,
            run_id="r1",
            codebase="foo",
            start_time=now - timedelta(hours=1),
            finish_time=now,
        )
    # runner_url is None: a QA review would fail to tell the runner.
    client = await create_client(
        aiohttp_client, db, user={"email": "alice@example.com", "groups": []}
    )

    resp = await client.post("/cupboard/api/run/r1", json={"verdict": "rejected"})
    assert resp.status == 400
    assert await resp.text() == "no verdict in the form"

    resp = await client.post("/cupboard/api/run/r1", data={"verdict": "approved"})
    assert resp.status == 200
    assert await resp.json() == {"verdict": "approved", "review-comment": None}
    for verdict in ("unreviewed", "bogus"):
        resp = await client.post("/cupboard/api/run/r1", data={"verdict": verdict})
        assert resp.status == 422
        assert await resp.json() == {
            "verdict": ["Must be one of: approved, rejected, abstained, reschedule."]
        }
    async with db.acquire() as conn:
        rows = await conn.fetch("SELECT run_id, reviewer, verdict FROM review")
    assert [tuple(row) for row in rows] == [("r1", "alice@example.com", "approved")]


async def test_qa_review_of_unknown_run(aiohttp_client, db):
    # runner_url is None: telling the runner about the review would fail.
    client = await create_client(
        aiohttp_client,
        db,
        user={"email": "alice@example.com", "groups": []},
        config='oauth2_provider { client_id: "site" }',
    )
    for verdict in ("approved", "reschedule"):
        resp = await client.post("/cupboard/api/run/r1", data={"verdict": verdict})
        assert (resp.status, await resp.text()) == (404, "no run r1")


async def test_run(aiohttp_client, db):
    async def handle_run(request):
        if request.match_info["run_id"] != "r1":
            return web.json_response({"reason": "no such run: r2"}, status=404)
        return web.json_response(
            {
                "id": "r1",
                "codebase": "foo",
                "campaign": "mycampaign",
                "publish_status": "unknown",
                "result_code": "success",
                "start_time": "2026-11-04T05:52:17Z",
                "finish_time": "2026-11-04T06:52:17Z",
                "command": "true",
                "description": "Fixed 2 issues",
                "debian_build": {"version": "1.0-1", "distribution": "unstable"},
            }
        )

    runner_app = web.Application()
    runner_app.router.add_get("/runs/{run_id}", handle_run)
    runner_client = await aiohttp_client(runner_app)
    client = await create_client(
        aiohttp_client, db, runner_url=str(runner_client.make_url("/"))
    )

    resp = await client.get("/api/run/r1")
    assert resp.status == 200
    assert await resp.json() == {
        "run_id": "r1",
        "codebase": "foo",
        "campaign": "mycampaign",
        "start_time": "2026-11-04T05:52:17+00:00",
        "finish_time": "2026-11-04T06:52:17+00:00",
        "command": "true",
        "description": "Fixed 2 issues",
        "build_info": {"version": "1.0-1", "distribution": "unstable"},
        "result_code": "success",
        "publish_status": "unknown",
    }
    resp = await client.get("/api/run/r2")
    assert resp.status == 404


async def test_run_logs(aiohttp_client, db):
    async def handle_log_index(request):
        if request.match_info["run_id"] != "r1":
            raise web.HTTPNotFound()
        return web.json_response(["build.log", "worker.log"])

    async def handle_log(request):
        key = (request.match_info["run_id"], request.match_info["filename"])
        responses = {
            ("r1", "worker.log"): web.Response(text="Opening branch\n"),
            ("r1", "build.log"): web.Response(status=500, text="storage unavailable"),
        }
        return responses.get(key, web.Response(status=404))

    runner_app = web.Application()
    runner_app.router.add_get("/log/{run_id}", handle_log_index)
    runner_app.router.add_get("/log/{run_id}/{filename}", handle_log)
    runner_client = await aiohttp_client(runner_app)
    client = await create_client(
        aiohttp_client, db, runner_url=str(runner_client.make_url("/"))
    )

    got = []
    for path in [
        "/api/run/r1/logs",
        "/api/run/r1/logs/worker.log",
        "/api/run/r1/logs/build.log",
        "/api/run/r1/logs/x.log",
        "/api/run/r2/logs",
        "/api/run/r2/logs/worker.log",
    ]:
        resp = await client.get(path)
        got.append((path, resp.status, resp.content_type, await resp.text()))
    assert got == [
        ("/api/run/r1/logs", 200, "application/json", '["build.log", "worker.log"]'),
        ("/api/run/r1/logs/worker.log", 200, "text/plain", "Opening branch\n"),
        (
            "/api/run/r1/logs/build.log",
            502,
            "text/plain",
            "Unable to read log file build.log for run r1",
        ),
        ("/api/run/r1/logs/x.log", 404, "text/plain", ""),
        ("/api/run/r2/logs", 404, "text/plain", "404: Not Found"),
        ("/api/run/r2/logs/worker.log", 404, "text/plain", ""),
    ]


@pytest.mark.parametrize(
    "path",
    ["/api/run/r1/logs/worker.log", "/cupboard/api/active-runs/r1/log/worker.log"],
)
async def test_run_log_is_streamed(aiohttp_client, db, path):
    first_part_received = asyncio.Event()

    async def handle_log(request):
        response = web.StreamResponse()
        await response.prepare(request)
        await response.write(b"first\n")
        await first_part_received.wait()
        await response.write(b"second\n")
        return response

    runner_app = web.Application()
    runner_app.router.add_get("/log/{run_id}/{filename}", handle_log)
    runner_client = await aiohttp_client(runner_app)
    client = await create_client(
        aiohttp_client, db, runner_url=str(runner_client.make_url("/"))
    )

    resp = await asyncio.wait_for(client.get(path), 10)
    assert await asyncio.wait_for(resp.content.readline(), 10) == b"first\n"
    first_part_received.set()
    assert await resp.read() == b"second\n"


async def test_run_log_head(aiohttp_client, db):
    runner_methods = []

    async def handle_log(request):
        runner_methods.append(request.method)
        return web.Response(text="Opening branch\n")

    runner_app = web.Application()
    runner_app.router.add_get("/log/{run_id}/{filename}", handle_log)
    runner_client = await aiohttp_client(runner_app)
    client = await create_client(
        aiohttp_client, db, runner_url=str(runner_client.make_url("/"))
    )

    status, headers, body = await raw_head(client, "/api/run/r1/logs/worker.log")
    assert (status, headers["Content-Length"], body, runner_methods) == (
        200,
        "15",
        b"",
        ["HEAD"],
    )


async def test_run_diff(aiohttp_client, db):
    runs = {
        "r1": {"result_branches": [], "vcs_type": "git"},
        "r2": {"result_branches": [{"role": "main"}], "vcs_type": None},
        "r3": {
            "result_branches": [{"role": "main", "revision": None}],
            "vcs_type": "git",
        },
    }

    async def handle_run(request):
        run_id = request.match_info["run_id"]
        if run_id not in runs:
            raise web.HTTPNotFound()
        return web.json_response(runs[run_id])

    runner_app = web.Application()
    runner_app.router.add_get("/runs/{run_id}", handle_run)
    runner_client = await aiohttp_client(runner_app)
    client = await create_client(
        aiohttp_client, db, runner_url=str(runner_client.make_url("/"))
    )

    got = []
    for path in [
        "/api/run/r0/diff",
        "/api/run/r1/diff",
        "/api/run/r2/diff",
        "/api/run/r2/diff?role=other",
        "/api/run/r3/diff",
    ]:
        resp = await client.get(path)
        got.append((path, resp.status, await resp.text()))
    assert got == [
        ("/api/run/r0/diff", 404, "404: Not Found"),
        ("/api/run/r1/diff", 404, "no main branch for run r1"),
        ("/api/run/r2/diff", 404, "Not in a VCS"),
        ("/api/run/r2/diff?role=other", 404, "no other branch for run r2"),
        ("/api/run/r3/diff", 200, "Branch deleted"),
    ]


async def test_archive_diff(aiohttp_client, db):
    seen = []

    async def handle_debdiff(request):
        run_id = request.match_info["run_id"]
        seen.append((run_id, dict(request.query)))
        if run_id == "r1":
            return web.Response(text="debdiff output", content_type="text/plain")
        if run_id == "r2":
            return web.json_response(
                {
                    "reason": "unchanged-run-not-found",
                    "message": "no unchanged run for run r2",
                },
                status=404,
            )
        if run_id == "r3":
            return web.json_response(
                {
                    "reason": "run-not-successful",
                    "message": "run r3 was not successful",
                    "unavailable_run_id": "r3",
                },
                status=422,
                headers={"unavailable_run_id": "r3"},
            )
        if run_id == "r5":
            return web.Response(text="Acceptable content types: text/html", status=406)
        return web.json_response(
            {"reason": "database-error", "message": "database error"}, status=500
        )

    differ_app = web.Application()
    differ_app.router.add_get("/debdiff/{run_id}", handle_debdiff)
    differ_client = await aiohttp_client(differ_app)
    client = await create_client(
        aiohttp_client, db, differ_url=str(differ_client.make_url("/"))
    )

    resp = await client.get("/api/run/r1/debdiff?filter_boring=1")
    assert (resp.status, resp.headers["Vary"], await resp.text()) == (
        200,
        "Accept",
        "debdiff output",
    )
    resp = await client.get("/api/run/r2/debdiff")
    assert (resp.status, await resp.json()) == (
        404,
        {
            "reason": "unchanged-run-not-found",
            "message": "no unchanged run for run r2",
            "unavailable_run_id": None,
        },
    )
    resp = await client.get("/api/run/r3/debdiff")
    assert (resp.status, await resp.text()) == (404, "Build r3 has no artifacts")
    resp = await client.get("/api/run/r4/debdiff")
    assert (resp.status, (await resp.json())["reason"]) == (
        503,
        "unable to retrieve binary diff: DebdiffRetrievalError('Unable to get debdiff: "
        '{"reason": "database-error", "message": "database error"}\')',
    )
    resp = await client.get("/api/run/r5/debdiff")
    assert (resp.status, await resp.text()) == (
        406,
        "Acceptable content types: text/html",
    )
    assert seen == [
        ("r1", {"jquery_url": "/_static/jquery.js", "filter_boring": "yes"}),
        ("r2", {"jquery_url": "/_static/jquery.js"}),
        ("r3", {"jquery_url": "/_static/jquery.js"}),
        ("r4", {"jquery_url": "/_static/jquery.js"}),
        ("r5", {"jquery_url": "/_static/jquery.js"}),
    ]


async def test_runner_log_index(aiohttp_client, db):
    runner_app = web.Application()

    async def _handle_log_index(request):
        run_id = request.match_info["run_id"]
        if run_id == "r1":
            return web.json_response(["worker.log", "build.log"])
        return web.json_response({"reason": f"No such run: {run_id}"}, status=404)

    runner_app.router.add_get("/log/{run_id}", _handle_log_index)
    runner_client = await aiohttp_client(runner_app)

    client = await create_client(
        aiohttp_client, db, runner_url=str(runner_client.make_url("/"))
    )

    resp = await client.get(
        "/cupboard/api/active-runs/r1/log/", headers={"Accept": "application/json"}
    )
    assert resp.status == 200
    assert await resp.json() == ["worker.log", "build.log"]
    resp = await client.get(
        "/cupboard/api/active-runs/r1/log/", headers={"Accept": "text/plain"}
    )
    assert await resp.text() == "worker.log\nbuild.log\n"
    resp = await client.get("/cupboard/api/active-runs/r2/log/")
    assert resp.status == 404
    assert await resp.json() == {"reason": "No such run: r2"}


async def _runner_client(aiohttp_client, received, responses):
    """Start a runner that records POST bodies and answers from `responses`."""
    runner_app = web.Application()

    async def _handle(request):
        received.append((request.path, await request.json()))
        # A response object can be sent only once, so send a copy.
        resp = responses[request.path]
        return web.Response(
            body=resp.body,
            status=resp.status,
            content_type=resp.content_type,
            charset=resp.charset,
        )

    async def _queue_position(request):
        return web.json_response({"position": 3, "wait_time": 60.0})

    for path in responses:
        runner_app.router.add_post(path, _handle)
    runner_app.router.add_get("/queue/position", _queue_position)
    return await aiohttp_client(runner_app)


async def _schedule_client(aiohttp_client, db, received, responses, user=True):
    runner_client = await _runner_client(aiohttp_client, received, responses)
    return await create_client(
        aiohttp_client,
        db,
        runner_url=str(runner_client.make_url("/")),
        user={"email": "alice@example.com", "groups": []} if user else None,
    )


async def test_codebase_schedule_forwards_to_runner(aiohttp_client, db):
    received: list[tuple[str, dict]] = []
    body = {"campaign": "mycampaign", "codebase": "foo", "queue_position": 1}
    client = await _schedule_client(
        aiohttp_client, db, received, {"/schedule": web.json_response(body)}
    )

    resp = await client.post(
        "/api/mycampaign/c/foo/schedule", data={"refresh": "1", "offset": "5"}
    )
    assert resp.status == 200
    assert await resp.json() == body
    assert received == [
        (
            "/schedule",
            {
                "campaign": "mycampaign",
                "codebase": "foo",
                "refresh": True,
                "requester": "alice@example.com",
                "bucket": "manual",
                "offset": 5.0,
            },
        )
    ]


async def test_codebase_schedule_needs_login(aiohttp_client, db):
    received: list[tuple[str, dict]] = []
    client = await _schedule_client(
        aiohttp_client,
        db,
        received,
        {"/schedule": web.json_response({})},
        user=False,
    )

    resp = await client.post("/api/mycampaign/c/foo/schedule")
    assert resp.status == 401
    assert received == []


async def test_schedule_bad_input(aiohttp_client, db):
    received: list[tuple[str, dict]] = []
    client = await _schedule_client(
        aiohttp_client, db, received, {"/schedule": web.json_response({})}
    )

    resp = await client.post(
        "/api/mycampaign/c/foo/schedule", data={"offset": "x", "refresh": "x"}
    )
    assert resp.status == 400
    assert await resp.json() == {
        "offset": ["Not a valid number."],
        "refresh": ["Not a valid boolean."],
    }
    assert received == []


def test_schedule_request_rejects_nan_and_inf():
    for value in ["nan", "inf"]:
        with pytest.raises(ValidationError) as e:
            ScheduleRequestSchema().load({"offset": value})
        assert e.value.messages == {
            "offset": ["Special numeric values (nan or infinity) are not permitted."]
        }


async def test_run_schedule_sends_offset_as_number(aiohttp_client, db):
    received: list[tuple[str, dict]] = []
    scheduled = {"campaign": "mycampaign", "codebase": "foo", "offset": 5.0}
    client = await _schedule_client(
        aiohttp_client,
        db,
        received,
        {
            "/schedule": web.json_response(scheduled),
            "/schedule-control": web.json_response(scheduled),
        },
    )

    resp = await client.post("/cupboard/api/run/1/reschedule", data={"offset": "5"})
    assert resp.status == 200
    assert await resp.json() == scheduled
    resp = await client.post(
        "/cupboard/api/run/1/schedule-control", data={"offset": "5"}
    )
    assert resp.status == 200
    assert await resp.json() == {
        **scheduled,
        "queue_position": 3,
        "queue_wait_time": 60.0,
    }
    common = {"run_id": "1", "refresh": False, "requester": "alice@example.com"}
    assert received == [
        ("/schedule", {**common, "bucket": "manual", "offset": 5.0}),
        ("/schedule-control", {**common, "offset": 5.0}),
    ]


async def test_schedule_passes_through_runner_rejection(aiohttp_client, db):
    received: list[tuple[str, dict]] = []
    rejection = "Failed to deserialize the JSON body into the target type"
    client = await _schedule_client(
        aiohttp_client,
        db,
        received,
        {
            "/schedule": web.Response(text=rejection, status=422),
            "/schedule-control": web.json_response(
                {"reason": "Run not found"}, status=404
            ),
        },
    )

    resp = await client.post("/api/mycampaign/c/foo/schedule")
    assert resp.status == 422
    assert resp.content_type == "text/plain"
    assert await resp.text() == rejection
    resp = await client.post("/cupboard/api/run/nonexistent/schedule-control")
    assert resp.status == 404
    assert await resp.json() == {"reason": "Run not found"}


SCHEDULE_PATHS = [
    "/api/mycampaign/c/foo/schedule",
    "/cupboard/api/run/r1/reschedule",
    "/cupboard/api/run/r1/schedule-control",
]
NAVIGATE = {"Sec-Fetch-Mode": "navigate"}


async def test_schedule_form_without_javascript_goes_back(aiohttp_client, db):
    received: list[tuple[str, dict]] = []
    scheduled = {"campaign": "mycampaign", "codebase": "foo"}
    client = await _schedule_client(
        aiohttp_client,
        db,
        received,
        {
            "/schedule": web.json_response(scheduled),
            "/schedule-control": web.json_response(scheduled),
        },
    )
    page = str(client.make_url("/cupboard/c/foo/r1/"))
    referrers = [
        page,
        "https://elsewhere.example/cupboard/c/foo/r1/",
        str(client.make_url("/")) + "/elsewhere.example/",
        None,
    ]
    locations: dict[str, list[str]] = {}
    script_answers = {}
    for path in SCHEDULE_PATHS:
        for referrer in referrers:
            headers = dict(NAVIGATE, **({"Referer": referrer} if referrer else {}))
            resp = await client.post(
                path, data={"refresh": "1"}, headers=headers, allow_redirects=False
            )
            assert resp.status == 303
            locations.setdefault(path, []).append(resp.headers["Location"])
        # The page's script posts with fetch mode cors and gets the JSON.
        resp = await client.post(path, headers={"Sec-Fetch-Mode": "cors"})
        script_answers[path] = (resp.status, await resp.json())
    assert script_answers == {
        "/api/mycampaign/c/foo/schedule": (200, scheduled),
        "/cupboard/api/run/r1/reschedule": (200, scheduled),
        "/cupboard/api/run/r1/schedule-control": (
            200,
            {**scheduled, "queue_position": 3, "queue_wait_time": 60.0},
        ),
    }
    assert locations == {
        "/api/mycampaign/c/foo/schedule": ["/cupboard/c/foo/r1/"]
        + ["/mycampaign/c/foo/"] * 3,
        "/cupboard/api/run/r1/reschedule": ["/cupboard/c/foo/r1/"]
        + ["/cupboard/run/r1/"] * 3,
        "/cupboard/api/run/r1/schedule-control": ["/cupboard/c/foo/r1/"]
        + ["/cupboard/run/r1/"] * 3,
    }
    assert [(path, body["refresh"]) for path, body in received] == (
        [("/schedule", True)] * 4
        + [("/schedule", False)]
        + [("/schedule", True)] * 4
        + [("/schedule", False)]
        + [("/schedule-control", True)] * 4
        + [("/schedule-control", False)]
    )


async def test_schedule_form_without_javascript_shows_error(aiohttp_client, db):
    received: list[tuple[str, dict]] = []
    client = await _schedule_client(
        aiohttp_client,
        db,
        received,
        {
            "/schedule": web.Response(text="Unknown codebase <foo>", status=422),
            "/schedule-control": web.json_response(
                {"reason": "Run not found"}, status=404
            ),
        },
    )
    page = str(client.make_url("/cupboard/c/foo/r1/"))
    pages = {}
    for path, data in [
        ("/api/mycampaign/c/foo/schedule", {}),
        ("/cupboard/api/run/r1/reschedule", {"offset": "x"}),
        ("/cupboard/api/run/r1/schedule-control", {}),
    ]:
        resp = await client.post(path, data=data, headers=dict(NAVIGATE, Referer=page))
        assert resp.content_type == "text/html"
        section = BeautifulSoup(await resp.text(), "html.parser").find(
            id="schedule-failed"
        )
        assert section is not None
        message = section.p
        assert message is not None
        pages[path] = (
            resp.status,
            message.get_text(),
            [a["href"] for a in section.find_all("a")],
        )
    assert pages == {
        "/api/mycampaign/c/foo/schedule": (
            422,
            "Failed to schedule new run: Unknown codebase <foo>",
            ["/cupboard/c/foo/r1/"],
        ),
        "/cupboard/api/run/r1/reschedule": (
            400,
            'Failed to schedule new run: {"offset": ["Not a valid number."]}',
            ["/cupboard/c/foo/r1/"],
        ),
        "/cupboard/api/run/r1/schedule-control": (
            404,
            'Failed to schedule control run: {"reason": "Run not found"}',
            ["/cupboard/c/foo/r1/"],
        ),
    }
    assert [path for path, body in received] == ["/schedule", "/schedule-control"]


async def test_schedule_form_without_javascript_needs_login(aiohttp_client, db):
    received: list[tuple[str, dict]] = []
    client = await _schedule_client(
        aiohttp_client, db, received, {"/schedule": web.json_response({})}, user=False
    )
    page = str(client.make_url("/cupboard/c/foo/r1/"))
    for path in SCHEDULE_PATHS:
        resp = await client.post(
            path, headers=dict(NAVIGATE, Referer=page), allow_redirects=False
        )
        assert resp.status == 303
        assert resp.headers["Location"] == str(URL("/login").with_query(url=page))
    assert received == []
