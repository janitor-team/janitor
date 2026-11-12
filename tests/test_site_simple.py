#!/usr/bin/python
# Copyright (C) 2022 Jelmer Vernooij <jelmer@jelmer.uk>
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
import base64
import hashlib
import inspect
import json
import pathlib
import re
import tempfile
from datetime import datetime, timedelta, timezone

import aiohttp
import asyncpg
import pytest
import pytest_asyncio
from aiohttp import web
from aiohttp.test_utils import make_mocked_request
from bs4 import BeautifulSoup
from fakeredis.aioredis import FakeRedis
from yarl import URL

import janitor.site
from janitor import utcnow
from janitor.config import read_string as read_config_string
from janitor.site.pkg import generate_done_list
from janitor.site.simple import create_app, handle_repo_list, main_async
from janitor.vcs import RemoteBzrVcsManager, RemoteGitVcsManager

from .conftest import _insert_run


@pytest_asyncio.fixture()
async def database_location(postgresql_factory):
    with postgresql_factory() as postgresql:
        yield postgresql.url()


def create_config(database_location=None, extra=""):
    return read_config_string(f"""
campaign {{
  name: "lintian-fixes"
}}
artifact_location: "{tempfile.mkdtemp()}"
{f'database_location: "{database_location}"' if database_location else ""}
{extra}
""")


@pytest.mark.parametrize("setting", ["campaign", "redis_location"])
async def test_main_without_setting(tmp_path, setting):
    lines = {
        "campaign": 'campaign { name: "lintian-fixes" }',
        "redis_location": 'redis_location: "redis://localhost"',
    }
    del lines[setting]
    path = tmp_path / "janitor.conf"
    path.write_text("\n".join(lines.values()))
    with pytest.raises(SystemExit) as e:
        await main_async(["--config", str(path)])
    assert e.value.code == f"{path} has no {setting}"


async def test_create_app():
    await create_app(config=create_config(), redis=FakeRedis())


async def test_codebase_query_redirect(aiohttp_client, database_location):
    _private_app, app = await create_app(
        config=create_config(database_location), redis=FakeRedis()
    )
    client = await aiohttp_client(app)
    resp = await client.get(
        "/lintian-fixes/c", params={"codebase": "foo"}, allow_redirects=False
    )
    assert resp.status == 302
    assert resp.headers["Location"] == "/lintian-fixes/c/foo/"


async def test_ws_notifications_forwards_redis_channels(
    aiohttp_client, database_location
):
    redis = FakeRedis()
    _private_app, app = await create_app(
        config=create_config(database_location), redis=redis
    )
    client = await aiohttp_client(app)
    async with client.ws_connect(
        "/ws/notifications", timeout=aiohttp.ClientWSTimeout(ws_close=0.1)
    ) as ws:
        for _ in range(100):
            if app["topic_notifications"].subscriptions:
                break
            await asyncio.sleep(0.01)
        link = "http://192.168.1.5:8080/"
        queue = {"processing": [{"worker_link": link, "backchannel": {"my_url": link}}]}
        hidden = {
            "processing": [{"worker_link": None, "backchannel": {"my_url": None}}]
        }
        for channel in ["publish", "merge-proposal", "queue", "result"]:
            expected = hidden if channel == "queue" else queue
            payload = json.dumps(queue)
            for _ in range(100):
                if await redis.publish(channel, payload):
                    break
                await asyncio.sleep(0.01)
            assert await ws.receive_json(timeout=5) == [channel, expected]


async def test_ws_notifications_unsubscribes_on_close(
    aiohttp_client, database_location
):
    _private_app, app = await create_app(
        config=create_config(database_location), redis=FakeRedis()
    )
    client = await aiohttp_client(app)
    subscriptions = app["topic_notifications"].subscriptions
    async with client.ws_connect("/ws/notifications") as ws:
        while not subscriptions:
            await asyncio.sleep(0.01)
        assert await asyncio.wait_for(ws.close(), 5)
        assert ws.close_code == aiohttp.WSCloseCode.OK
    for _ in range(100):
        if not subscriptions:
            break
        await asyncio.sleep(0.01)
    assert not subscriptions


async def test_codebase_query_redirect_missing_param_returns_400(
    aiohttp_client, database_location
):
    _private_app, app = await create_app(
        config=create_config(database_location), redis=FakeRedis()
    )
    client = await aiohttp_client(app)
    resp = await client.get("/lintian-fixes/c", allow_redirects=False)
    assert resp.status == 400


async def test_codebase_query_redirect_empty_param_returns_400(
    aiohttp_client, database_location
):
    _private_app, app = await create_app(
        config=create_config(database_location), redis=FakeRedis()
    )
    client = await aiohttp_client(app)
    resp = await client.get(
        "/lintian-fixes/c", params={"codebase": ""}, allow_redirects=False
    )
    assert resp.status == 400


async def test_private_ready(aiohttp_client):
    private_app, _app = await create_app(config=create_config(), redis=FakeRedis())
    client = await aiohttp_client(private_app)
    resp = await client.get("/ready")
    assert resp.status == 200
    assert await resp.text() == "ok"


@pytest.mark.parametrize("encoding", ["json", "form"])
async def test_webhook_github_push_requires_runner(
    aiohttp_client, database_location, encoding
):
    _private_app, app = await create_app(
        config=create_config(database_location), redis=FakeRedis()
    )
    client = await aiohttp_client(app)
    payload = {
        "ref": "refs/heads/main",
        "after": "0" * 40,
        "repository": {
            "clone_url": "https://github.com/jelmer/example",
            "html_url": "https://github.com/jelmer/example",
            "git_url": "git://github.com/jelmer/example.git",
            "ssh_url": "git@github.com:jelmer/example.git",
            "default_branch": "main",
        },
    }
    if encoding == "json":
        body = {"json": payload}
    else:
        body = {"data": {"payload": json.dumps(payload)}}
    resp = await client.post("/webhook", headers={"X-GitHub-Event": "push"}, **body)
    assert resp.status == 503


@pytest.mark.parametrize(
    "content_type, data, error",
    [
        (
            "application/x-www-form-urlencoded",
            b"payload=\xff",
            "Invalid form body: 'utf-8' codec can't decode byte 0xff in position 8: "
            "invalid start byte",
        ),
        (
            "application/x-www-form-urlencoded; charset=bogus",
            b"payload={}",
            "Invalid form body: unknown encoding: bogus",
        ),
        (
            "application/json; charset=bogus",
            b"{}",
            "Invalid JSON body: unknown encoding: bogus",
        ),
    ],
    ids=["form-not-utf8", "form-charset", "json-charset"],
)
async def test_webhook_undecodable_body(
    aiohttp_client, database_location, content_type, data, error
):
    _private_app, app = await create_app(
        config=create_config(database_location), redis=FakeRedis()
    )
    client = await aiohttp_client(app)
    resp = await client.post(
        "/webhook",
        headers={"X-Gitea-Event": "push", "Content-Type": content_type},
        data=data,
    )
    assert (resp.status, await resp.text()) == (400, error)


@pytest.mark.parametrize(
    "headers, payload, errors",
    [
        (
            {"X-Gitea-Event": "push"},
            {"ref": "refs/heads/main"},
            {
                "after": ["Missing data for required field."],
                "repository": ["Missing data for required field."],
            },
        ),
        (
            {"X-GitHub-Event": "push"},
            {
                "ref": "refs/heads/main",
                "repository": {"clone_url": "https://example.com/example"},
            },
            {"after": ["Missing data for required field."]},
        ),
        (
            {"X-GitHub-Event": "push"},
            {"ref": "refs/heads/main", "after": "0" * 40, "repository": "example"},
            {"repository": {"_schema": ["Invalid input type."]}},
        ),
        (
            {"X-Launchpad-Event-Type": "bzr:push:0.1"},
            {},
            {
                "bzr_branch_path": ["Missing data for required field."],
                "new": ["Missing data for required field."],
            },
        ),
        (
            {"X-Gitlab-Event": "Push Hook"},
            [],
            {"_schema": ["Invalid input type."]},
        ),
    ],
    ids=["gitea", "github", "github-wrong-type", "launchpad", "not-an-object"],
)
async def test_webhook_push_with_a_bad_body(
    aiohttp_client, database_location, headers, payload, errors
):
    _private_app, app = await create_app(
        config=create_config(database_location), redis=FakeRedis()
    )
    client = await aiohttp_client(app)
    resp = await client.post("/webhook", headers=headers, json=payload)
    assert resp.status == 400
    assert await resp.text() == f"Invalid webhook body: {errors}"


@pytest.mark.parametrize(
    "scenario", ["new", "known", "no-urls", "lookup-error", "schedule-error"]
)
async def test_webhook_push_schedules_via_runner(
    aiohttp_client, database_location, scenario
):
    branch_url = "https://github.com/jelmer/example"
    stored_revision = "git-v1:" + "a" * 40
    scan_time = datetime(2000, 1, 1)
    conn = await asyncpg.connect(database_location)
    try:
        await conn.execute(
            "INSERT INTO codebase "
            "(name, branch_url, url, vcs_type, vcs_last_revision, last_scanned) "
            "VALUES ($1, $2, $2, $3, $4, $5)",
            "example",
            branch_url,
            "git",
            stored_revision,
            scan_time,
        )
        await conn.execute(
            "INSERT INTO named_publish_policy (name, per_branch_policy) VALUES "
            "('mypolicy', ARRAY[ROW('main', 'propose', NULL)"
            "::branch_publish_policy])"
        )
        await conn.execute(
            "INSERT INTO candidate (campaign, command, codebase, publish_policy) "
            "VALUES ('lintian-fixes', 'true', 'example', 'mypolicy')"
        )
        now = utcnow()
        await _insert_run(
            conn,
            run_id="run-1",
            codebase="example",
            campaign="lintian-fixes",
            start_time=now - timedelta(minutes=30),
            finish_time=now,
        )
        await conn.execute(
            "INSERT INTO new_result_branch (run_id, role, remote_name, "
            "base_revision, revision) VALUES ('run-1', 'main', 'main', 'base', "
            "'revid')"
        )
    finally:
        await conn.close()

    scheduled = []
    lookups = []

    async def handle_codebases(request):
        lookups.append(request.query.getall("branch_url", []))
        if scenario == "lookup-error":
            raise web.HTTPServiceUnavailable()
        return web.json_response(
            [
                {
                    "name": "example",
                    "branch_url": branch_url,
                    "vcs_last_revision": stored_revision,
                }
            ]
        )

    async def handle_schedule(request):
        scheduled.append(await request.json())
        if scenario == "schedule-error":
            raise web.HTTPServiceUnavailable()
        return web.json_response({})

    runner_app = web.Application()
    runner_app.router.add_get("/codebases", handle_codebases)
    runner_app.router.add_post("/schedule", handle_schedule)
    runner_client = await aiohttp_client(runner_app)

    _private_app, app = await create_app(
        config=create_config(database_location),
        redis=FakeRedis(),
        runner_url=str(runner_client.make_url("/")),
    )
    client = await aiohttp_client(app)
    resp = await client.post(
        "/webhook",
        headers={"X-GitHub-Event": "push"},
        json={
            "ref": "refs/heads/main",
            "after": ("a" if scenario == "known" else "b") * 40,
            "repository": {}
            if scenario == "no-urls"
            else {
                "clone_url": "https://github.com/jelmer/example",
                "html_url": "https://github.com/jelmer/example",
                "git_url": "git://github.com/jelmer/example.git",
                "ssh_url": "git@github.com:jelmer/example.git",
                "default_branch": "main",
            },
        },
    )
    if scenario.endswith("-error"):
        assert resp.status == 502
    else:
        assert (resp.status, await resp.json()) == (
            200,
            {
                "rescheduled": {"example": ["lintian-fixes"]}
                if scenario == "new"
                else {},
                "urls": [] if scenario == "no-urls" else [branch_url],
            },
        )
    if scenario == "no-urls":
        assert lookups == []
    else:
        assert len(lookups) == 1
        assert branch_url in lookups[0]
    expected_schedule = [
        {
            "campaign": "lintian-fixes",
            "codebase": "example",
            "requester": "Push hook for https://github.com/jelmer/example",
            "bucket": "hook",
        }
    ]
    assert scheduled == (
        expected_schedule if scenario in {"new", "schedule-error"} else []
    )
    conn = await asyncpg.connect(database_location)
    try:
        row = await conn.fetchrow(
            "SELECT vcs_last_revision, last_scanned FROM codebase WHERE name = 'example'"
        )
        assert row["vcs_last_revision"] == stored_revision
        assert row["last_scanned"] == scan_time
    finally:
        await conn.close()


async def test_webhook_gitlab_push_matches_codebase(aiohttp_client, database_location):
    branch_url = "https://gitlab.com/jelmer/example.git"

    async def handle_codebases(request):
        assert branch_url in request.query.getall("branch_url")
        return web.json_response(
            [{"name": "example", "branch_url": branch_url, "vcs_last_revision": None}]
        )

    runner = web.Application()
    runner.router.add_get("/codebases", handle_codebases)
    runner_client = await aiohttp_client(runner)
    _private_app, app = await create_app(
        config=create_config(database_location),
        redis=FakeRedis(),
        runner_url=str(runner_client.make_url("/")),
    )
    client = await aiohttp_client(app)
    resp = await client.post(
        "/webhook",
        headers={"X-Gitlab-Event": "Push Hook"},
        json={
            "ref": "refs/heads/main",
            "after": "0" * 40,
            "project": {
                "git_http_url": "https://gitlab.com/jelmer/example.git",
                "git_ssh_url": "git@gitlab.com:jelmer/example.git",
                "default_branch": "main",
            },
        },
    )
    assert (resp.status, await resp.json()) == (
        200,
        {"rescheduled": {}, "urls": ["https://gitlab.com/jelmer/example.git"]},
    )


async def test_candidates_with_multiple_unscored_does_not_500(
    aiohttp_client, database_location
):
    # The candidates page loads fine with two or more unscored candidates.
    conn = await asyncpg.connect(database_location)
    try:
        await conn.execute(
            "INSERT INTO codebase (name, branch_url, url, vcs_type) VALUES "
            "($1, $2, $2, $3), ($4, $5, $5, $3)",
            "foo",
            "https://example.com/foo.git",
            "git",
            "bar",
            "https://example.com/bar.git",
        )
        await conn.execute(
            "INSERT INTO candidate (codebase, campaign, command) VALUES "
            "($1, $2, $3), ($4, $2, $3)",
            "foo",
            "lintian-fixes",
            "true",
            "bar",
        )
    finally:
        await conn.close()

    _private_app, app = await create_app(
        config=create_config(database_location), redis=FakeRedis()
    )
    client = await aiohttp_client(app)
    resp = await client.get("/lintian-fixes/candidates")
    assert resp.status == 200


async def test_merge_proposal_without_url_returns_400(
    aiohttp_client, database_location
):
    _private_app, app = await create_app(
        config=create_config(database_location), redis=FakeRedis()
    )
    client = await aiohttp_client(app)
    resp = await client.get("/lintian-fixes/merge-proposal")
    assert resp.status == 400
    assert await resp.text() == "no url specified"


async def _start_provider(aiohttp_server, *, userinfo=None):
    """A local server standing in for the OpenID provider."""

    async def handle_discovery(request):
        base = request.url.origin()
        return web.json_response(
            {
                "authorization_endpoint": str(base / "authorize"),
                "token_endpoint": str(base / "token"),
                "userinfo_endpoint": str(base / "userinfo"),
            }
        )

    async def handle_token(request):
        form = await request.post()
        assert (form["grant_type"], form["code"], form["code_verifier"]) == (
            "authorization_code",
            "authcode",
            "myverifier",
        )
        return web.json_response(
            {
                "token_type": "Bearer",
                "access_token": "the-access-token",
            }
        )

    async def handle_userinfo(request):
        assert request.headers["Authorization"] == "Bearer the-access-token"
        return web.json_response(userinfo)

    provider_app = web.Application()
    provider_app.router.add_get("/.well-known/openid-configuration", handle_discovery)
    provider_app.router.add_post("/token", handle_token)
    provider_app.router.add_get("/userinfo", handle_userinfo)
    return await aiohttp_server(provider_app)


async def _openid_site(
    aiohttp_client,
    database_location,
    provider=None,
    groups="",
    external_url="https://example.com/",
):
    base_url = f'base_url: "{provider.make_url("/")}"' if provider else ""
    oauth2_provider = f"""oauth2_provider {{
  client_id: "test-client"
  client_secret: "test-secret"
  {base_url}
  {groups}
}}"""
    _private_app, app = await create_app(
        config=create_config(database_location, oauth2_provider),
        external_url=external_url,
        redis=FakeRedis(),
    )
    client = await aiohttp_client(app)
    if "openid_ready" not in app:
        # Under a path, create_app() returns the app that the site is mounted in.
        (mount,) = [
            r
            for r in app.router.resources()
            if isinstance(r, web.PrefixedSubAppResource)
        ]
        app = mount.get_info()["app"]
    await asyncio.wait_for(app["openid_ready"].wait(), 10)
    return client


def _login_links(html):
    soup = BeautifulSoup(html, "html.parser")
    return [a.get_text() for a in soup.select('a[href^="/login?"]')]


async def test_oauth_callback_without_state(
    aiohttp_client, aiohttp_server, database_location
):
    provider = await _start_provider(aiohttp_server)
    client = await _openid_site(aiohttp_client, database_location, provider)
    resp = await client.get("/oauth/callback", params={"code": "some-code"})
    assert (resp.status, await resp.text()) == (400, "state variable mismatch")


async def test_oauth_callback_without_code_verifier(
    aiohttp_client, aiohttp_server, database_location
):
    provider = await _start_provider(aiohttp_server)
    client = await _openid_site(aiohttp_client, database_location, provider)
    resp = await client.get(
        "/oauth/callback",
        params={"code": "authcode", "state": "mystate"},
        cookies={"state": "mystate"},
    )
    assert (resp.status, await resp.text()) == (400, "no code_verifier cookie")


async def test_login_link_with_provider(
    aiohttp_client, aiohttp_server, database_location
):
    provider = await _start_provider(aiohttp_server)
    client = await _openid_site(aiohttp_client, database_location, provider)
    resp = await client.get("/lintian-fixes/candidates")
    assert resp.status == 200
    assert _login_links(await resp.text()) == ["Login"]


@pytest.mark.parametrize("external_url", ["https://example.com/", None])
async def test_login_redirects_to_provider(
    aiohttp_client, aiohttp_server, database_location, external_url
):
    provider = await _start_provider(aiohttp_server)
    client = await _openid_site(
        aiohttp_client, database_location, provider, external_url=external_url
    )
    resp = await client.get("/login", allow_redirects=False)
    assert resp.status == 302
    location = URL(resp.headers["Location"])
    assert location.with_query(None) == provider.make_url("/authorize")
    assert dict(location.query) == {
        "client_id": "test-client",
        "redirect_uri": "https://example.com/oauth/callback"
        if external_url
        else str(client.make_url("/oauth/callback")),
        "response_type": "code",
        "scope": "openid email profile",
        "state": resp.cookies["state"].value,
        "code_challenge": base64.urlsafe_b64encode(
            hashlib.sha256(resp.cookies["code_verifier"].value.encode()).digest()
        )
        .decode()
        .rstrip("="),
        "code_challenge_method": "S256",
    }


async def _pending_gauge(private_client):
    metrics = await (await private_client.get("/metrics")).text()
    return [
        m for m in metrics.splitlines() if m.startswith("openid_discovery_pending ")
    ]


async def test_login_while_openid_discovery_pending(
    aiohttp_client, aiohttp_server, database_location
):
    asked = asyncio.Event()

    async def handle_discovery(request):
        asked.set()
        raise web.HTTPServiceUnavailable()

    provider_app = web.Application()
    provider_app.router.add_get("/.well-known/openid-configuration", handle_discovery)
    provider = await aiohttp_server(provider_app)
    oauth2_provider = f"""oauth2_provider {{
  client_id: "test-client"
  base_url: "{provider.make_url("/")}"
}}"""
    private_app, app = await create_app(
        config=create_config(database_location, oauth2_provider),
        external_url="https://example.com/",
        redis=FakeRedis(),
    )
    client = await aiohttp_client(app)
    private_client = await aiohttp_client(private_app)
    await asyncio.wait_for(asked.wait(), 5)
    login = await client.get("/login", allow_redirects=False)
    assert login.status == 503
    assert await login.text() == "openid discovery pending"
    assert (await _callback(client)).status == 503
    page = await client.get("/lintian-fixes/candidates")
    assert _login_links(await page.text()) == []
    health = await private_client.get("/health")
    assert health.status == 200
    assert await health.text() == "ok"
    # The gauge is shared by every site app in the process, so this test must
    # not run alongside another one.
    assert await _pending_gauge(private_client) == ["openid_discovery_pending 1.0"]
    await client.close()
    assert await _pending_gauge(private_client) == ["openid_discovery_pending 0.0"]


async def test_login_link_hidden_without_provider(aiohttp_client, database_location):
    # app["openid_config"] is always set, to None when login is disabled.
    client = await _openid_site(aiohttp_client, database_location)
    resp = await client.get("/lintian-fixes/candidates")
    assert (resp.status, _login_links(await resp.text())) == (200, [])


async def _callback(client, **cookies):
    return await client.get(
        "/oauth/callback",
        params={"code": "authcode", "state": "mystate"},
        cookies={"state": "mystate", "code_verifier": "myverifier", **cookies},
        allow_redirects=False,
    )


async def _add_session(client, session_id, userinfo):
    async with client.app.database.acquire() as conn:
        await conn.execute(
            "INSERT INTO site_session (id, userinfo) VALUES ($1, $2)",
            session_id,
            userinfo,
        )


async def _get_session(client, session_id):
    async with client.app.database.acquire() as conn:
        return await conn.fetchval(
            "SELECT userinfo FROM site_session WHERE id = $1", session_id
        )


@pytest.mark.parametrize(
    "userinfo, groups",
    [
        ({"name": "Alice", "email": "alice@example.com"}, []),
        ({"name": "Alice", "email": "alice@example.com", "groups": None}, []),
        ({"name": "Alice", "email": "alice@example.com", "groups": ["x"]}, ["x"]),
    ],
)
async def test_oauth_callback_defaults_missing_groups_claim(
    aiohttp_client, aiohttp_server, database_location, userinfo, groups
):
    provider = await _start_provider(aiohttp_server, userinfo=userinfo)
    client = await _openid_site(
        aiohttp_client, database_location, provider, groups='admin_group: "admins"'
    )
    resp = await _callback(client)
    session_id = resp.cookies["session_id"].value
    page = await client.get(
        "/lintian-fixes/candidates", cookies={"session_id": session_id}
    )
    stored = await _get_session(client, session_id)
    assert (resp.status, page.status, stored["groups"]) == (302, 200, groups)


async def test_api_tokens(aiohttp_client, aiohttp_server, database_location):
    alice = {"sub": "alice", "name": "Alice", "groups": []}
    provider = await _start_provider(aiohttp_server, userinfo=alice)
    client = await _openid_site(aiohttp_client, database_location, provider)
    cookie = (await _callback(client)).cookies["session_id"]
    alice_session = {"session_id": cookie.value}
    await _add_session(client, "bob", {"sub": "bob", "groups": []})
    bob_session = {"session_id": "bob"}
    as_json = {"Accept": "application/json"}

    async def call(method, path, cookies=None, token=None, data=None):
        headers = {} if token is None else {"Authorization": f"Bearer {token}"}
        resp = await client.request(
            method,
            path,
            cookies=cookies,
            headers={**as_json, **headers},
            data=data,
            allow_redirects=False,
        )
        return resp.status, await resp.text()

    async def create(**data):
        resp = await client.post("/api-tokens", cookies=alice_session, data=data)
        soup = BeautifulSoup(await resp.text(), "html.parser")
        token_tag = soup.find(id="token")
        assert token_tag is not None
        return resp.status, token_tag.get_text()

    async def listed():
        resp = await client.get(
            "/api-tokens", cookies=alice_session, headers={"Accept": "text/html"}
        )
        soup = BeautifulSoup(await resp.text(), "html.parser")
        section = soup.find(id="api-tokens")
        assert section is not None
        return [form["action"] for form in section.find_all("form")]

    (status, token), (_, short_token) = await create(), await create(days="7")
    token_hash = hashlib.sha256(token.encode()).hexdigest()
    short_hash = hashlib.sha256(short_token.encode()).hexdigest()
    tokens = await (await client.get("/api-tokens", cookies=alice_session)).json()
    async with client.app.database.acquire() as conn:
        lifetimes = await conn.fetch(
            "SELECT (expires_at - created)::text FROM site_api_token ORDER BY created"
        )
    assert status == 201
    assert [t["hash"] for t in tokens] == [token_hash, short_hash]
    assert [r[0] for r in lifetimes] == ["30 days", "7 days"]
    assert await listed() == [
        "/api-tokens",
        f"/api-tokens/{token_hash}/delete",
        f"/api-tokens/{short_hash}/delete",
    ]
    async with client.app.database.acquire() as conn:
        await conn.execute(
            "UPDATE site_api_token SET expires_at = NOW() - INTERVAL '1 second' "
            "WHERE hash = $1",
            short_hash,
        )
    schedule = "/api/lintian-fixes/c/foo/schedule"
    bad = {"offset": "x"}
    assert await listed() == ["/api-tokens", f"/api-tokens/{token_hash}/delete"]
    assert [
        await call("POST", schedule, token=token, data=bad),
        await call("POST", schedule, token=short_token, data=bad),
        await call("POST", schedule, token="the-access-token", data=bad),
        await call("GET", "/api-tokens", token=token),
        await call("POST", "/api-tokens", token=token),
        await call("POST", "/api-tokens", cookies=alice_session, data={"days": 31}),
        await call("GET", "/api-tokens", cookies=bob_session),
        await call("DELETE", f"/api-tokens/{token_hash}", cookies=bob_session),
        await call("POST", f"/api-tokens/{token_hash}/delete", cookies=alice_session),
        await call("POST", schedule, token=token, data=bad),
    ] == [
        (400, '{"offset": ["Not a valid number."]}'),
        (401, "token expired"),
        (401, "invalid token"),
        (401, "401: Unauthorized"),
        (401, "401: Unauthorized"),
        (400, "days must be one of 7, 30, 60, 90"),
        (200, "[]"),
        (404, "no such token"),
        (303, "303: See Other"),
        (401, "invalid token"),
    ]
    # Deleting a token also deletes the expired ones.
    async with client.app.database.acquire() as conn:
        assert await conn.fetchval("SELECT COUNT(*) FROM site_api_token") == 0


async def test_result_file_log_from_runner(aiohttp_client, database_location):
    async def handle_log(request):
        key = (request.match_info["run_id"], request.match_info["filename"])
        responses = {
            ("run-id", "build.log"): web.Response(text="log"),
            ("run-id", "worker.log"): web.Response(
                status=500, text="storage unavailable"
            ),
        }
        return responses.get(key, web.Response(status=404))

    runner_app = web.Application()
    runner_app.router.add_get("/log/{run_id}/{filename}", handle_log)
    runner_client = await aiohttp_client(runner_app)
    _private_app, app = await create_app(
        config=create_config(database_location),
        redis=FakeRedis(),
        runner_url=str(runner_client.make_url("/")),
    )
    client = await aiohttp_client(app)

    got = []
    for name in ["build.log", "worker.log", "dist.log"]:
        resp = await client.get(f"/lintian-fixes/pkg/pkg/run-id/{name}")
        got.append((name, resp.status, await resp.text()))
    resp = await client.get("/lintian-fixes/pkg/,,/run-id/build.log")
    got.append((",,", resp.status, await resp.text()))
    assert got == [
        ("build.log", 200, "log"),
        ("worker.log", 502, "Unable to read log file worker.log for run run-id"),
        ("dist.log", 404, ""),
        (",,", 404, "404: Not Found"),
    ]

    # A browser gets the log as a page, with links to the run, the raw log and its end.
    resp = await client.get(
        "/lintian-fixes/pkg/pkg/run-id/build.log",
        headers={"Accept": "text/html,application/xhtml+xml,*/*;q=0.8"},
    )
    assert resp.content_type == "text/html"
    soup = BeautifulSoup(await resp.text(), "html.parser")
    assert [h1.get_text() for h1 in soup.select("#log h1")] == ["build.log"]
    assert [a["href"] for a in soup.select("#log a")] == [
        "/lintian-fixes/c/pkg/run-id",
        "/api/run/run-id/logs/build.log",
        "#log-end",
    ]
    assert [pre.get_text() for pre in soup.select("#log pre")] == ["log"]
    resp = await client.get(
        "/lintian-fixes/pkg/pkg/run-id/build.log",
        headers={"Accept": "application/json"},
    )
    assert resp.status == 406


async def test_result_file_artifact_from_runner(aiohttp_client, database_location):
    async def handle_artifact(request):
        key = (request.match_info["run_id"], request.match_info["filename"])
        responses = {
            ("run-id", "foo.deb"): web.Response(
                body=b"deb contents", content_type="application/octet-stream"
            ),
            ("run-id", "public.deb"): web.Response(
                status=307,
                headers={"Location": "https://storage.example.com/run-id/public.deb"},
            ),
            ("run-id", "broken.deb"): web.Response(status=500, text="storage failed"),
        }
        return responses.get(key, web.Response(status=404))

    runner_app = web.Application()
    runner_app.router.add_get("/runs/{run_id}/artifacts/{filename}", handle_artifact)
    runner_client = await aiohttp_client(runner_app)
    _private_app, app = await create_app(
        config=create_config(database_location),
        redis=FakeRedis(),
        runner_url=str(runner_client.make_url("/")),
    )
    client = await aiohttp_client(app)

    got = []
    for name in ["foo.deb", "public.deb", "broken.deb", "missing.deb"]:
        resp = await client.get(
            f"/lintian-fixes/pkg/pkg/run-id/{name}", allow_redirects=False
        )
        got.append((name, resp.status, resp.headers.get("Location"), await resp.read()))
    assert got == [
        ("foo.deb", 200, None, b"deb contents"),
        (
            "public.deb",
            307,
            "https://storage.example.com/run-id/public.deb",
            b"307: Temporary Redirect",
        ),
        (
            "broken.deb",
            502,
            None,
            b"Unable to retrieve artifact broken.deb for run run-id",
        ),
        ("missing.deb", 404, None, b"No artifact missing.deb for run run-id"),
    ]


async def test_repo_list(aiohttp_client):
    repositories = {"git": ["bar", "foo"], "bzr": ["baz"]}

    async def handle_list(request):
        if request.headers["Accept"] == "application/json":
            return web.json_response(repositories[request.match_info["vcs"]])
        return web.Response(text="<ul><li>bar</li></ul>", content_type="text/html")

    store_app = web.Application()
    store_app.router.add_get("/{vcs}/", handle_list)
    store_client = await aiohttp_client(store_app)
    app = {
        "http_client_session": store_client.session,
        "vcs_managers": {
            "git": RemoteGitVcsManager(str(store_client.make_url("/git/"))),
            "bzr": RemoteBzrVcsManager(str(store_client.make_url("/bzr/"))),
        },
    }

    for vcs, names in repositories.items():
        request = make_mocked_request(
            "GET", f"/{vcs}/", app=app, match_info={"vcs": vcs}
        )
        assert await inspect.unwrap(handle_repo_list)(request) == {
            "vcs": vcs,
            "repositories": names,
        }


async def test_oauth_callback_clears_state_cookie_with_matching_path(
    aiohttp_client, aiohttp_server, database_location
):
    provider = await _start_provider(
        aiohttp_server, userinfo={"email": "alice@example.com", "groups": []}
    )
    client = await _openid_site(aiohttp_client, database_location, provider)
    resp = await _callback(client)
    state = resp.cookies["state"]
    assert (resp.status, state.value, state["path"], state["max-age"]) == (
        302,
        "",
        "/oauth/callback",
        "0",
    )


ALICE = {"name": "Alice", "email": "alice@example.com", "groups": []}


async def test_logout_deletes_session_and_redirects_home(
    aiohttp_client, database_location
):
    client = await _openid_site(aiohttp_client, database_location)
    await _add_session(client, "mysession", ALICE)
    resp = await client.post(
        "/logout", cookies={"session_id": "mysession"}, allow_redirects=False
    )
    assert resp.status == 302
    assert resp.headers["Location"] == "/"
    assert resp.cookies["session_id"]["max-age"] == "0"
    assert await _get_session(client, "mysession") is None


async def test_logout_get_keeps_session(aiohttp_client, database_location):
    # A plain GET, as from a link or image on another site, must not log out.
    client = await _openid_site(aiohttp_client, database_location)
    await _add_session(client, "mysession", ALICE)
    resp = await client.get(
        "/logout", cookies={"session_id": "mysession"}, allow_redirects=False
    )
    assert resp.status == 405
    assert await _get_session(client, "mysession") == ALICE


async def test_logout_without_session_cookie_still_redirects(
    aiohttp_client, database_location
):
    client = await _openid_site(aiohttp_client, database_location)
    resp = await client.post("/logout", allow_redirects=False)
    assert resp.status == 302
    assert resp.headers["Location"] == "/"


def _fingerprints_of(exported):
    """Fingerprints of the keys in an exported gpg keyring blob."""
    import gpg

    with tempfile.TemporaryDirectory() as home, gpg.Context(home_dir=home) as ctx:
        return [i.fpr for i in ctx.key_import(exported).imports]


def _listed_fingerprints(html):
    """Fingerprints of the "pub" lines on the credentials page."""
    soup = BeautifulSoup(html, "html.parser")
    texts = [pre.get_text() for pre in soup.find_all("pre")]
    return [t.split("]", 1)[1].split()[0] for t in texts if t.startswith("pub ")]


async def _keys_client(
    aiohttp_client,
    aiohttp_server,
    database_location,
    publisher_keys=None,
    archiver_keys=None,
):
    """A site client whose publisher and archiver report the given keys."""

    async def handle_credentials(request):
        return web.json_response(
            {"ssh_keys": [], "pgp_keys": publisher_keys, "hosting": []}
        )

    async def handle_pgp_keys(request):
        return web.json_response(archiver_keys)

    keys_app = web.Application()
    keys_app.router.add_get("/credentials", handle_credentials)
    keys_app.router.add_get("/pgp_keys", handle_pgp_keys)
    url = str((await aiohttp_server(keys_app)).make_url("/"))
    _private_app, app = await create_app(
        config=create_config(database_location),
        redis=FakeRedis(),
        publisher_url=None if publisher_keys is None else url,
        archiver_url=None if archiver_keys is None else url,
    )
    return await aiohttp_client(app)


# A real throwaway ed25519 public key, generated for these tests only.
IMPORTABLE_KEY = """-----BEGIN PGP PUBLIC KEY BLOCK-----

mDMEar0oJhYJKwYBBAHaRw8BAQdAWau9EcHXu85QZP6cSXl9uDQKWcUj6Tgc5RmJ
43UAUYu0Lkphbml0b3IgQXJjaGl2ZSBUZXN0IDxhcmNoaXZlQGV4YW1wbGUuaW52
YWxpZD6IkAQTFgoAOBYhBN0jaZX8b8oPr+Lq8hAB/UU1IsftBQJqvSgmAhsBBQsJ
CAcCBhUKCQgLAgQWAgMBAh4BAheAAAoJEBAB/UU1Isft02IBAMrmlhteLroJuhsx
4iq/LqRXcMt5een+7jJ4EJWQPOoGAP4qjF1yjfQ0uXEHv2FK3rzd19WzeyH2TJJM
fQ0QDRZHAg==
=6omt
-----END PGP PUBLIC KEY BLOCK-----
"""
# The packets inside the armor, which a minimal export of the key gives back.
IMPORTABLE_KEY_PACKETS = base64.b64decode("".join(IMPORTABLE_KEY.splitlines()[2:-2]))
IMPORTABLE_KEY_FPR = "DD236995FC6FCA0FAFE2EAF21001FD453522C7ED"


@pytest.mark.parametrize(
    "publisher, archiver, path",
    [(True, False, "/pgp_keys"), (False, True, "/archive-keyring.gpg")],
)
async def test_keyring_route_with_only_one_url(
    aiohttp_client, aiohttp_server, database_location, publisher, archiver, path
):
    keys = [IMPORTABLE_KEY]
    client = await _keys_client(
        aiohttp_client,
        aiohttp_server,
        database_location,
        keys if publisher else None,
        keys if archiver else None,
    )
    resp = await client.get(path)
    assert (resp.status, await resp.read()) == (200, IMPORTABLE_KEY_PACKETS)


# A key with its user ID stripped, so gpg considers it and imports nothing.
UNIMPORTABLE_KEY = """-----BEGIN PGP PUBLIC KEY BLOCK-----

mDMEar0oJxYJKwYBBAHaRw8BAQdA9qrKXk+/Z/Nhoh3VwHWzxvL7tuan/xkvJj/O
TgsWBY8=
=e2Qc
-----END PGP PUBLIC KEY BLOCK-----
"""

# A second one, for a janitor part way through a key rotation.
ROTATED_KEY = """-----BEGIN PGP PUBLIC KEY BLOCK-----

mDMEar0skRYJKwYBBAHaRw8BAQdAdjP/XCUejUxYvBfe37nEIrJAvTae82vu6fK6
2VEPyk60MEphbml0b3IgUm90YXRpb24gVGVzdCA8cm90YXRpb25AZXhhbXBsZS5p
bnZhbGlkPoiQBBMWCgA4FiEEPLD9OJtBhxgNbxuyYNypMR4xQyMFAmq9LJECGwEF
CwkIBwIGFQoJCAsCBBYCAwECHgECF4AACgkQYNypMR4xQyOVMwEA/xWVBmH7Ik5Y
+fK14Gbeo/Jxl5LAr59BaRRRW+cJJacBAPK0h/Yr0xM13MbcmIQk16oqLiWl9rHq
L8H3TRy4UukF
=642X
-----END PGP PUBLIC KEY BLOCK-----
"""

ROTATED_KEY_FPR = "3CB0FD389B4187180D6F1BB260DCA9311E314323"


async def test_keyring_routes_without_keys_return_404(
    aiohttp_client, aiohttp_server, database_location
):
    client = await _keys_client(
        aiohttp_client, aiohttp_server, database_location, [], []
    )
    resp = await client.get("/pgp_keys")
    assert (resp.status, await resp.text()) == (404, "The publisher has no PGP keys.")
    resp = await client.get("/archive-keyring.gpg")
    assert (resp.status, await resp.text()) == (404, "The archiver has no PGP keys.")


async def test_pgp_keys_does_not_serve_other_keys_of_the_keyring(
    aiohttp_client, aiohttp_server, database_location
):
    # The keyring routes share one gpg home, so the archive key stays in it.
    client = await _keys_client(
        aiohttp_client,
        aiohttp_server,
        database_location,
        [UNIMPORTABLE_KEY],
        [IMPORTABLE_KEY],
    )
    seeded = await client.get("/archive-keyring.gpg")
    assert _fingerprints_of(await seeded.read()) == [IMPORTABLE_KEY_FPR]
    resp = await client.get("/pgp_keys")
    assert (resp.status, await resp.read()) == (
        502,
        b"None of the reported PGP keys could be imported.",
    )


@pytest.mark.parametrize(
    "publisher_keys, listed",
    [
        ([], []),
        ([IMPORTABLE_KEY, ROTATED_KEY], [IMPORTABLE_KEY_FPR, ROTATED_KEY_FPR]),
    ],
)
async def test_credentials_lists_only_the_reported_keys(
    aiohttp_client, aiohttp_server, database_location, publisher_keys, listed
):
    client = await _keys_client(
        aiohttp_client,
        aiohttp_server,
        database_location,
        publisher_keys,
        [IMPORTABLE_KEY],
    )
    seeded = await client.get("/archive-keyring.gpg")
    assert _fingerprints_of(await seeded.read()) == [IMPORTABLE_KEY_FPR]
    resp = await client.get("/credentials")
    assert (resp.status, _listed_fingerprints(await resp.text())) == (200, listed)


async def test_pgp_keys_serves_every_reported_key(
    aiohttp_client, aiohttp_server, database_location
):
    client = await _keys_client(
        aiohttp_client, aiohttp_server, database_location, [IMPORTABLE_KEY, ROTATED_KEY]
    )
    resp = await client.get("/pgp_keys")
    assert (resp.status, _fingerprints_of(await resp.read())) == (
        200,
        [IMPORTABLE_KEY_FPR, ROTATED_KEY_FPR],
    )


async def test_login_keeps_only_a_url_the_site_serves(
    aiohttp_client, aiohttp_server, database_location
):
    provider = await _start_provider(aiohttp_server)
    client = await _openid_site(aiohttp_client, database_location, provider)
    answers = {}
    for url in [
        "/cupboard/queue",
        "https://example.com/cupboard/queue?limit=5",
        "https://example.com:443/cupboard/queue",
        "https://example.com:8443/cupboard/queue",
        "/no-such-page",
        "/cupboard/../../grafana/",
        "//evil.example",
        "/\\evil.example",
        "http://evil.example//evil.example",
        "https://xn--/cupboard/queue",
    ]:
        resp = await client.get("/login", params={"url": url}, allow_redirects=False)
        back_url = resp.cookies.get("back_url")
        answers[url] = (resp.status, back_url.value if back_url else await resp.text())
    assert answers == {
        "/cupboard/queue": (302, "/cupboard/queue"),
        "https://example.com/cupboard/queue?limit=5": (302, "/cupboard/queue?limit=5"),
        "https://example.com:443/cupboard/queue": (302, "/cupboard/queue"),
        "https://example.com:8443/cupboard/queue": (400, "invalid url"),
        "/no-such-page": (400, "invalid url"),
        "/cupboard/../../grafana/": (400, "invalid url"),
        "//evil.example": (400, "invalid url"),
        "/\\evil.example": (400, "invalid url"),
        "http://evil.example//evil.example": (400, "invalid url"),
        "https://xn--/cupboard/queue": (400, "invalid url"),
    }


async def test_logged_out_navigation_comes_back_after_login(
    aiohttp_client, aiohttp_server, database_location
):
    provider = await _start_provider(aiohttp_server)
    client = await _openid_site(
        aiohttp_client, database_location, provider, external_url=None
    )
    page = str(client.make_url("/api-tokens"))
    back_urls = []
    for method, path, headers in [
        ("GET", "/api-tokens", {}),
        ("POST", "/api-tokens/abc/delete", {"Referer": page}),
        ("POST", "/api-tokens/abc/delete", {}),
    ]:
        resp = await client.request(
            method,
            path,
            headers={"Sec-Fetch-Mode": "navigate", **headers},
            allow_redirects=False,
        )
        login = await client.get(resp.headers["Location"], allow_redirects=False)
        assert login.status == 302
        back_url = login.cookies.get("back_url")
        back_urls.append(back_url.value if back_url else None)
    assert back_urls == ["/api-tokens", "/api-tokens", None]


async def test_oauth_callback_goes_back_only_to_a_url_the_site_serves(
    aiohttp_client, aiohttp_server, database_location
):
    # back_url is a plain cookie, so a request can set it without /login.
    provider = await _start_provider(
        aiohttp_server, userinfo={"email": "alice@example.com", "groups": []}
    )
    client = await _openid_site(aiohttp_client, database_location, provider)
    locations = {}
    for back_url in ["/cupboard/queue", "//evil.example", "https://evil.example/"]:
        resp = await _callback(client, back_url=back_url)
        locations[back_url] = (resp.status, resp.headers["Location"])
    assert locations == {
        "/cupboard/queue": (302, "/cupboard/queue"),
        "//evil.example": (302, "/"),
        "https://evil.example/": (302, "/"),
    }


async def test_generate_done_list(aiohttp_server):
    run = {
        "mode": "push",
        "change_set": "run-1",
        "codebase": "foo",
        "delay": 60,
        "campaign": "lintian-fixes",
        "result": {},
        "id": "run-1",
        "absorbed_at": "2026-11-12T10:00:00Z",
        "merged_by": None,
        "merge_proposal_url": None,
    }
    received = []

    async def handle_absorbed(request):
        # Like the publisher, which wants an RFC 3339 time with an offset.
        since = datetime.fromisoformat(request.query["since"])
        if since.tzinfo is None:
            raise web.HTTPBadRequest(text="Invalid date format for 'since' parameter")
        received.append(request.query["since"])
        assert request.query["campaign"] == "lintian-fixes"
        return web.json_response({"runs": [run], "oldest": "2026-11-01T00:00:00Z"})

    publisher_app = web.Application()
    publisher_app.router.add_get("/absorbed", handle_absorbed)
    publisher = await aiohttp_server(publisher_app)

    plus_two = timezone(timedelta(hours=2))
    async with aiohttp.ClientSession() as session:
        result = await generate_done_list(
            session,
            str(publisher.make_url("/")),
            "lintian-fixes",
            datetime(2026, 11, 12),
        )
        await generate_done_list(
            session,
            str(publisher.make_url("/")),
            "lintian-fixes",
            datetime(2026, 11, 12, 10, 0, tzinfo=plus_two),
        )
    assert result == {
        "oldest": datetime(2026, 11, 1, tzinfo=timezone.utc),
        "runs": [
            {**run, "absorbed_at": datetime(2026, 11, 12, 10, 0, tzinfo=timezone.utc)}
        ],
        "campaign": "lintian-fixes",
        "since": datetime(2026, 11, 12, tzinfo=timezone.utc),
    }
    # A time without an offset is read as UTC, one with an offset is
    # passed on as it is.
    assert received == ["2026-11-12T00:00:00+00:00", "2026-11-12T10:00:00+02:00"]


def test_templates_link_under_the_site_root():
    templates = pathlib.Path(janitor.site.__file__).parent / "templates"
    found = [
        f"{path.relative_to(templates)}: {m.group()}"
        for path in sorted(templates.rglob("*.html"))
        for m in re.finditer(
            r"""(href|src|action)="/[^/]|["']/(api|cupboard|_static|login)\b""",
            path.read_text(),
        )
    ]
    assert found == []


async def test_site_under_the_path_of_its_external_url(
    aiohttp_client, database_location
):
    # publisher_url sets up GPG, whose cleanup add_subapp() must accept.
    _private_app, app = await create_app(
        config=create_config(database_location),
        external_url="https://example.com/janitor/",
        publisher_url="http://publisher.invalid/",
        redis=FakeRedis(),
    )
    client = await aiohttp_client(app)
    assert (await client.get("/lintian-fixes/candidates")).status == 404
    for path in ["/", "/lintian-fixes/candidates"]:
        resp = await client.get("/janitor" + path)
        assert resp.status == 200, path
        soup = BeautifulSoup(await resp.text(), "html.parser")
        links = [
            tag[attr]
            for attr in ("href", "src", "action")
            for tag in soup.select(f'[{attr}^="/"]')
        ]
        assert [link for link in links if not link.startswith("/janitor/")] == []


async def test_login_under_the_path_of_the_external_url(
    aiohttp_client, aiohttp_server, database_location
):
    provider = await _start_provider(aiohttp_server, userinfo=ALICE)
    client = await _openid_site(
        aiohttp_client,
        database_location,
        provider,
        external_url="https://example.com/janitor/",
    )
    resp = await client.get(
        "/janitor/login",
        params={"url": "https://example.com/janitor/cupboard/queue"},
        allow_redirects=False,
    )
    redirect_uri = URL(resp.headers["Location"]).query["redirect_uri"]
    assert redirect_uri == "https://example.com/janitor/oauth/callback"
    assert resp.cookies["back_url"]["path"] == "/janitor/"
    assert resp.cookies["code_verifier"]["path"] == "/janitor/oauth/callback"
    resp = await client.get(
        "/janitor/oauth/callback",
        params={"code": "authcode", "state": "mystate"},
        cookies={"state": "mystate", "code_verifier": "myverifier"},
        allow_redirects=False,
    )
    assert resp.headers["Location"] == "/janitor/cupboard/queue"
    assert resp.cookies["session_id"]["path"] == "/janitor/"
