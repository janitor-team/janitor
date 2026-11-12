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

"""OpenID support."""

import asyncio
import base64
import contextlib
import hashlib
import json
import logging
import os
import secrets
import uuid
from typing import Optional

import aiohttp
from aiohttp import web
from aiohttp_openmetrics import Gauge
from marshmallow import EXCLUDE, Schema, ValidationError, fields
from yarl import URL

from . import create_background_task, site_root

# Seconds a user has to log in at the provider before the login cookies are gone.
LOGIN_STATE_MAX_AGE = 10 * 60

# Module level, so every site app in the process shares it: with more than one
# app, it shows what the last app to change it set.
openid_discovery_pending = Gauge(
    "openid_discovery_pending", "Whether the OpenID discovery has yet to succeed"
)


class OpenIDConfigurationSchema(Schema):
    """The parts of the provider's OpenID configuration that login uses."""

    class Meta:
        """Ignore the many fields a provider sends that login does not read."""

        unknown = EXCLUDE

    authorization_endpoint = fields.String(required=True)
    token_endpoint = fields.String(required=True)
    userinfo_endpoint = fields.String(required=True)


def _require_openid_config(request):
    """Return the provider's configuration, or raise if login cannot work now."""
    config = request.app["openid_config"]
    if config is None:
        raise web.HTTPNotFound(text="login is disabled on this instance")
    if not config:
        raise web.HTTPServiceUnavailable(text="openid discovery pending")
    return config


def _oauth2_client_setting(request, name):
    """Return the OAuth2 client_id or client_secret, or raise if it is not set."""
    value = getattr(request.app["config"].oauth2_provider, name) or os.environ.get(
        f"OAUTH2_{name.upper()}"
    )
    if not value:
        raise web.HTTPServiceUnavailable(text=f"no OAuth2 {name} configured")
    return value


@web.middleware
async def openid_middleware(request, handler):
    session_id = request.cookies.get("session_id")
    if session_id is not None:
        async with request.app.database.acquire() as conn:
            userinfo = await conn.fetchval(
                "SELECT userinfo FROM site_session WHERE id = $1", session_id
            )
    else:
        userinfo = None
    request["user"] = userinfo
    resp = await handler(request)
    return resp


async def _site_path(request, raw: str) -> Optional[str]:
    """Return raw as a path, if this site or the cupboard next to it serves it."""
    try:
        url = URL(raw)
        host = url.host
    except ValueError:
        return None
    if url.absolute:
        # The login links carry the full URL of the page.
        site = request.app["external_url"] or request.url
        # Not origin(): it keeps a written default port, so :443 would not match.
        if (url.scheme, host, url.port) != (site.scheme, site.host, site.port):
            return None
        url = url.relative()
    elif url.scheme:
        return None
    # The browser would resolve these, maybe to a path outside the site.
    if any(part in (".", "..") for part in url.path.split("/")):
        return None
    if url.path.startswith(site_root(request) + "/cupboard/"):
        return str(url)
    match = await request.app.router.resolve(request.clone(rel_url=url))
    if match.http_exception is not None:
        return None
    return str(url)


def _code_challenge(code_verifier: str) -> str:
    """Return the PKCE S256 challenge for a verifier (RFC 7636)."""
    digest = hashlib.sha256(code_verifier.encode("ascii")).digest()
    return base64.urlsafe_b64encode(digest).rstrip(b"=").decode("ascii")


async def handle_oauth_callback(request):
    code = request.query.get("code")
    state_code = request.query.get("state")
    if not state_code or request.cookies.get("state") != state_code:
        return web.Response(status=400, text="state variable mismatch")
    try:
        code_verifier = request.cookies["code_verifier"]
    except KeyError as e:
        raise web.HTTPBadRequest(text="no code_verifier cookie") from e
    openid_config = _require_openid_config(request)
    token_url = URL(openid_config["token_endpoint"])
    redirect_uri = (request.app["external_url"] or request.url).join(
        request.app.router["oauth2-callback"].url_for()
    )
    params = {
        "code": code,
        "client_id": _oauth2_client_setting(request, "client_id"),
        "client_secret": _oauth2_client_setting(request, "client_secret"),
        "grant_type": "authorization_code",
        "redirect_uri": str(redirect_uri),
        "code_verifier": code_verifier,
    }
    async with request.app["http_client_session"].post(token_url, data=params) as resp:
        if resp.status != 200:
            return web.json_response(
                status=resp.status,
                data={
                    "error": "token-error",
                    "message": f"received response {resp.status}",
                },
            )
        resp = await resp.json()
        if resp["token_type"].lower() != "bearer":
            return web.Response(
                status=500,
                text="Expected bearer token, got {}".format(resp["token_type"]),
            )
        access_token = resp["access_token"]

    home = site_root(request) + "/"
    back_url = await _site_path(request, request.cookies.get("back_url", home)) or home

    async with request.app["http_client_session"].get(
        openid_config["userinfo_endpoint"],
        headers={"Authorization": f"Bearer {access_token}"},
        raise_for_status=True,
    ) as resp:
        userinfo = await resp.json()
    # Some providers send no groups claim, or null; is_admin reads it on every page.
    userinfo["groups"] = userinfo.get("groups") or []
    session_id = str(uuid.uuid4())
    async with request.app.database.acquire() as conn:
        await conn.execute(
            """
INSERT INTO site_session (id, userinfo) VALUES ($1, $2)
""",
            session_id,
            userinfo,
        )

    # TODO(jelmer): Store access token / refresh token?

    callback_path = request.app.router["oauth2-callback"].url_for()
    resp = web.HTTPFound(back_url)

    resp.del_cookie("state", path=callback_path)
    resp.del_cookie("code_verifier", path=callback_path)
    resp.del_cookie("back_url", path=home)
    resp.set_cookie(
        "session_id",
        session_id,
        path=home,
        secure=True,
        httponly=True,
        samesite="Strict",
    )
    return resp


async def discover_openid_config(app, oauth2_provider_base_url):
    """Fill in app["openid_config"] from the provider, and return whether it worked."""
    url = URL(oauth2_provider_base_url) / ".well-known" / "openid-configuration"
    try:
        async with app["http_client_session"].get(url) as resp:
            if resp.status != 200:
                logging.warning(
                    "Unable to find openid configuration (%s): %s",
                    resp.status,
                    await resp.read(),
                )
                return False
            try:
                body = await resp.json()
            except (
                aiohttp.ContentTypeError,
                json.JSONDecodeError,
                UnicodeDecodeError,
            ):
                logging.warning(
                    "Invalid openid configuration at %s", url, exc_info=True
                )
                return False
    except (aiohttp.ClientError, asyncio.TimeoutError):
        logging.warning(
            "Unable to reach openid configuration at %s", url, exc_info=True
        )
        return False
    try:
        config = OpenIDConfigurationSchema().load(body)
    except ValidationError as e:
        logging.warning("Invalid openid configuration at %s: %s", url, e.messages)
        return False
    app["openid_config"].update(config)
    openid_discovery_pending.set(0)
    app["openid_ready"].set()
    return True


def openid_retry_delays():
    """Seconds to wait between discovery attempts: 1, doubling up to 5 minutes."""
    delay = 1
    while True:
        yield delay
        delay = min(delay * 2, 5 * 60)


async def retry_openid_discovery(app, oauth2_provider_base_url, delays):
    for delay in delays:
        if await discover_openid_config(app, oauth2_provider_base_url):
            return
        await asyncio.sleep(delay)


async def handle_logout(request):
    session_id = request.cookies.get("session_id")
    if session_id is not None:
        async with request.app.database.acquire() as conn:
            await conn.execute("DELETE FROM site_session WHERE id = $1", session_id)
    home = site_root(request) + "/"
    resp = web.HTTPFound(home)
    resp.del_cookie("session_id", path=home)
    return resp


async def handle_login(request):
    state = str(uuid.uuid4())
    code_verifier = secrets.token_urlsafe(32)
    callback_path = request.app.router["oauth2-callback"].url_for()
    location = URL(
        _require_openid_config(request)["authorization_endpoint"]
    ).with_query(
        {
            "client_id": _oauth2_client_setting(request, "client_id"),
            "redirect_uri": str(
                (request.app["external_url"] or request.url).join(callback_path)
            ),
            "response_type": "code",
            "scope": "openid email profile",
            "state": state,
            "code_challenge": _code_challenge(code_verifier),
            "code_challenge_method": "S256",
        }
    )
    response = web.HTTPFound(location)
    for name, value in [("state", state), ("code_verifier", code_verifier)]:
        response.set_cookie(
            name,
            value,
            max_age=LOGIN_STATE_MAX_AGE,
            path=callback_path,
            httponly=True,
            secure=True,
        )
    if "url" in request.query:
        target = await _site_path(request, request.query["url"])
        if target is None:
            raise web.HTTPBadRequest(text="invalid url")
        home = site_root(request) + "/"
        response.set_cookie("back_url", target, path=home)
    return response


def setup_openid(app, oauth2_provider_base_url: Optional[str]):
    app.middlewares.insert(0, openid_middleware)
    app.router.add_get("/login", handle_login, name="login")
    app.router.add_post("/logout", handle_logout, name="logout")
    app.router.add_get("/oauth/callback", handle_oauth_callback, name="oauth2-callback")
    # None when login is disabled, empty until discovery works.
    app["openid_config"] = None
    # Set once login works, or right away when login is disabled.
    app["openid_ready"] = asyncio.Event()
    if not oauth2_provider_base_url:
        openid_discovery_pending.set(0)
        app["openid_ready"].set()
        return
    # Filled in place, since the app is frozen once it has started.
    app["openid_config"] = {}

    async def openid_discovery(app):
        openid_discovery_pending.set(1)
        task = create_background_task(
            retry_openid_discovery(
                app, oauth2_provider_base_url, openid_retry_delays()
            ),
            "openid discovery",
        )
        yield
        task.cancel()
        with contextlib.suppress(asyncio.CancelledError):
            await task
        openid_discovery_pending.set(0)

    app.cleanup_ctx.append(openid_discovery)
