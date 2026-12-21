"""Tests for the OpenID discovery of the site."""

import asyncio
import contextlib
import itertools
import logging
from collections.abc import Callable

import aiohttp
import pytest
from aiohttp import web
from yarl import URL

from janitor.config import read_string
from janitor.site.openid import (
    discover_openid_config,
    handle_login,
    openid_retry_delays,
    retry_openid_discovery,
)

OPENID_CONFIGURATION = {
    "issuer": "https://provider.example/",
    "authorization_endpoint": "https://provider.example/authorize",
    "token_endpoint": "https://provider.example/token",
    "userinfo_endpoint": "https://provider.example/userinfo",
}


async def _discovery_provider(aiohttp_server, *answers):
    """A provider giving answers to discovery requests in turn, then the last again.

    Returns the server and the list of answers given so far.
    """
    given: list[Callable[[], web.Response]] = []

    async def handle_discovery(request):
        answer = answers[min(len(given), len(answers) - 1)]
        given.append(answer)
        return answer()

    provider_app = web.Application()
    provider_app.router.add_get("/.well-known/openid-configuration", handle_discovery)
    return await aiohttp_server(provider_app), given


@contextlib.asynccontextmanager
async def _discovery_app():
    """What discover_openid_config uses of the site app, before discovery."""
    async with aiohttp.ClientSession() as session:
        yield {
            "http_client_session": session,
            "openid_config": {},
            "openid_ready": asyncio.Event(),
        }


def _discovery_warning(caplog):
    """The message of the one record openid.py logged, checked to be a warning.

    openid.py logs through the root logger, so records of other loggers are
    left out.
    """
    (record,) = [r for r in caplog.records if r.name == "root"]
    assert record.levelno == logging.WARNING
    return record.getMessage()


async def test_discover_openid_config(aiohttp_server):
    provider, _given = await _discovery_provider(
        aiohttp_server, lambda: web.json_response(OPENID_CONFIGURATION)
    )
    async with _discovery_app() as app:
        assert await discover_openid_config(app, str(provider.make_url("/")))
    assert app["openid_config"] == {
        "authorization_endpoint": "https://provider.example/authorize",
        "token_endpoint": "https://provider.example/token",
        "userinfo_endpoint": "https://provider.example/userinfo",
    }
    assert app["openid_ready"].is_set()


@pytest.mark.parametrize(
    "answer",
    [
        pytest.param(lambda: web.json_response({}), id="empty-object"),
        pytest.param(lambda: web.json_response([1]), id="not-an-object"),
        pytest.param(
            lambda: web.json_response({"error": "temporarily_unavailable"}),
            id="error-object",
        ),
        pytest.param(
            lambda: web.json_response(
                {
                    key: value
                    for key, value in OPENID_CONFIGURATION.items()
                    if key != "userinfo_endpoint"
                }
            ),
            id="missing-endpoint",
        ),
        pytest.param(
            lambda: web.Response(content_type="application/json"), id="empty-body"
        ),
        pytest.param(
            lambda: web.Response(text="{", content_type="application/json"),
            id="malformed-json",
        ),
        pytest.param(
            lambda: web.Response(body=b"\xff", content_type="application/json"),
            id="not-utf-8",
        ),
        pytest.param(
            lambda: web.Response(text="<p>Down</p>", content_type="text/html"),
            id="html-page",
        ),
    ],
)
async def test_discover_openid_config_invalid(aiohttp_server, caplog, answer):
    provider, _given = await _discovery_provider(aiohttp_server, answer)
    async with _discovery_app() as app:
        assert not await discover_openid_config(app, str(provider.make_url("/")))
    assert app["openid_config"] == {}
    assert not app["openid_ready"].is_set()
    message = _discovery_warning(caplog)
    assert message.startswith("Invalid openid configuration at ")


async def test_discover_openid_config_server_error(aiohttp_server, caplog):
    provider, _given = await _discovery_provider(
        aiohttp_server, lambda: web.Response(status=503)
    )
    async with _discovery_app() as app:
        assert not await discover_openid_config(app, str(provider.make_url("/")))
    assert app["openid_config"] == {}
    message = _discovery_warning(caplog)
    assert message.startswith("Unable to find openid configuration (503)")


async def test_discover_openid_config_unreachable(aiohttp_server, caplog):
    provider, _given = await _discovery_provider(aiohttp_server)
    url = str(provider.make_url("/"))
    await provider.close()
    async with _discovery_app() as app:
        assert not await discover_openid_config(app, url)
    assert app["openid_config"] == {}
    message = _discovery_warning(caplog)
    assert message.startswith("Unable to reach openid configuration at ")


async def test_retry_openid_discovery(aiohttp_server):
    provider, given = await _discovery_provider(
        aiohttp_server,
        lambda: web.Response(status=503),
        lambda: web.Response(text="<p>Down</p>", content_type="text/html"),
        lambda: web.json_response(OPENID_CONFIGURATION),
    )
    async with _discovery_app() as app:
        await retry_openid_discovery(
            app, str(provider.make_url("/")), itertools.repeat(0, 3)
        )
    assert len(given) == 3
    assert app["openid_config"]["token_endpoint"] == "https://provider.example/token"


def test_openid_retry_delays():
    assert list(itertools.islice(openid_retry_delays(), 11)) == [
        1,
        2,
        4,
        8,
        16,
        32,
        64,
        128,
        256,
        300,
        300,
    ]


async def _login_client(aiohttp_client, config):
    app = web.Application()
    app.router.add_get("/login", handle_login, name="login")
    app.router.add_get("/oauth/callback", handle_login, name="oauth2-callback")
    app["openid_config"] = OPENID_CONFIGURATION
    app["external_url"] = None
    app["config"] = read_string(config)
    return await aiohttp_client(app)


async def test_login_redirects_to_provider(aiohttp_client):
    client = await _login_client(
        aiohttp_client,
        'oauth2_provider { base_url: "https://provider.example/" client_id: "site" }',
    )
    resp = await client.get("/login", allow_redirects=False)
    assert resp.status == 302
    location = URL(resp.headers["Location"])
    assert location.with_query(None) == URL("https://provider.example/authorize")
    assert location.query["client_id"] == "site"


async def test_login_without_client_id(aiohttp_client):
    client = await _login_client(
        aiohttp_client, 'oauth2_provider { base_url: "https://provider.example/" }'
    )
    resp = await client.get("/login", allow_redirects=False)
    assert resp.status == 503
    assert await resp.text() == "no OAuth2 client_id configured"
