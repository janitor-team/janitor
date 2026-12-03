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

"""Serve the Janitor site."""

import asyncio
import functools
import json
import logging
import os
import re
import sys
import time
from datetime import datetime
from typing import Any, Optional

import aiohttp_jinja2
import aiozipkin
import mimeparse
from aiohttp import ClientConnectorError, ClientError, ClientSession, web
from aiohttp.web_middlewares import normalize_path_middleware
from aiohttp.web_urldispatcher import URL
from aiohttp_openmetrics import metrics, metrics_middleware
from jinja2 import select_autoescape
from redis.exceptions import ConnectionError as RedisConnectionError
from redis.exceptions import TimeoutError as RedisTimeoutError

from .. import CODEBASE_REGEX, state
from ..config import Config
from ..vcs import VcsManager, get_vcs_managers_from_config
from . import (
    TEMPLATE_ENV,
    hide_private_worker_links,
    serve_run_log,
    template_loader,
)
from .api_tokens import setup_api_tokens
from .common import html_template, render_template_for_request
from .openid import setup_openid
from .pubsub import Topic, pubsub_handler
from .setup import (
    setup_artifact_manager,
    setup_gpg,
    setup_logfile_manager,
    setup_postgres,
    setup_redis,
)
from .webhook import is_webhook_request, parse_webhook

routes = web.RouteTableDef()
private_routes = web.RouteTableDef()


def create_background_task(fn, title):
    loop = asyncio.get_running_loop()
    task = loop.create_task(fn)

    def log_result(future):
        try:
            future.result()
        except asyncio.CancelledError:
            logging.debug("%s cancelled", title)
        except BaseException:
            logging.exception("%s failed", title)
        else:
            logging.debug("%s succeeded", title)

    task.add_done_callback(log_result)
    return task


async def get_credentials(session, publisher_url: URL):
    url = publisher_url / "credentials"
    async with session.get(url=url) as resp:
        if resp.status != 200:
            raise Exception("unexpected response")
        return await resp.json()


async def handle_simple(templatename, request):
    vs: dict[str, Any] = {}
    return web.Response(
        content_type="text/html",
        text=await render_template_for_request(templatename, request, vs),
        headers={"Vary": "Cookie"},
    )


@html_template("generic/start.html")
async def handle_generic_start(request):
    from ..config import get_campaign_config

    campaign = request.match_info["campaign"]
    campaign_config = get_campaign_config(request.app["config"], campaign)
    return {
        "campaign": campaign,
        "campaign_command": campaign_config.command if campaign_config else None,
    }


@html_template("generic/candidates.html", headers={"Vary": "Cookie"})
async def handle_generic_candidates(request):
    from .common import generate_candidates

    return await generate_candidates(
        request.app["pool"], campaign=request.match_info["campaign"]
    )


@html_template("merge-proposals.html", headers={"Vary": "Cookie"})
async def handle_merge_proposals(request):
    from .merge_proposals import write_merge_proposals

    campaign = request.match_info.get("campaign")
    return await write_merge_proposals(
        request.app["http_client_session"],
        request.app["publisher_url"],
        campaign,
    )


@html_template("merge-proposal.html", headers={"Vary": "Cookie"})
async def handle_merge_proposal(request):
    from .merge_proposals import write_merge_proposal

    try:
        url = request.query["url"]
    except KeyError as e:
        raise web.HTTPBadRequest(text="no url specified") from e
    return {
        **await write_merge_proposal(
            request.app["http_client_session"],
            request.app["publisher_url"],
            url,
        ),
        "campaign": request.match_info["campaign"],
    }


def import_pgp_keys(gpg_context, pgp_keys):
    """Import armored keys and return their fingerprints, or 502 if none import."""
    fprs: list[str] = []
    for keydata in pgp_keys:
        result = gpg_context.key_import(keydata.encode("utf-8"))
        # key_import returns a status string, not a result, when it saw no key.
        if isinstance(result, str):
            raise web.HTTPBadGateway(
                text=f"A reported PGP key could not be read: {result}"
            )
        fprs.extend(i.fpr for i in result.imports)
    if not fprs:
        raise web.HTTPBadGateway(
            text="None of the reported PGP keys could be imported."
        )
    return fprs


def export_pgp_keys(gpg_context, pgp_keys):
    """Import armored keys into gpg_context and export them again, minimised."""
    fprs = import_pgp_keys(gpg_context, pgp_keys)
    # gpgme cuts a pattern at its first NUL, so export one key at a time.
    exported = [gpg_context.key_export_minimal(fpr) for fpr in fprs]
    if not all(exported):
        raise web.HTTPBadGateway(text="Some PGP keys could not be exported.")
    return b"".join(exported)


@html_template("credentials.html", headers={"Vary": "Cookie"})
async def handle_credentials(request):
    import gpg

    try:
        credentials = await get_credentials(
            request.app["http_client_session"], request.app["publisher_url"]
        )
    except ClientConnectorError:
        return web.Response(status=500, text="Unable to retrieve credentials")
    pgp_fprs = (
        import_pgp_keys(request.app["gpg"], credentials["pgp_keys"])
        if credentials["pgp_keys"]
        else []
    )

    pgp_validity = {
        gpg.constants.VALIDITY_FULL: "full",
        gpg.constants.VALIDITY_MARGINAL: "marginal",
        gpg.constants.VALIDITY_NEVER: "never",
        gpg.constants.VALIDITY_ULTIMATE: "ultimate",
        gpg.constants.VALIDITY_UNDEFINED: "undefined",
        gpg.constants.VALIDITY_UNKNOWN: "unknown",
    }

    return {
        "format_pgp_date": lambda ts: time.strftime("%Y-%m-%d", time.localtime(ts)),
        "pgp_validity": pgp_validity.get,
        "pgp_algo": gpg.core.pubkey_algo_name,
        "ssh_keys": credentials["ssh_keys"],
        "pgp_keys": [k for fpr in pgp_fprs for k in request.app["gpg"].keylist(fpr)],
        "hosting": credentials["hosting"],
    }


async def handle_ssh_keys(request):
    credentials = await get_credentials(
        request.app["http_client_session"], request.app["publisher_url"]
    )
    return web.Response(
        text="\n".join(credentials["ssh_keys"]), content_type="text/plain"
    )


async def handle_pgp_keys(request):
    credentials = await get_credentials(
        request.app["http_client_session"], request.app["publisher_url"]
    )
    pgp_keys = credentials["pgp_keys"]
    if not pgp_keys:
        raise web.HTTPNotFound(text="The publisher has no PGP keys.")
    if request.match_info["extension"] == ".asc":
        return web.Response(
            text="\n".join(pgp_keys),
            content_type="application/pgp-keys",
        )
    return web.Response(
        body=export_pgp_keys(request.app["gpg"], pgp_keys),
        content_type="application/pgp-keys",
    )


async def handle_archive_keyring(request):
    url = URL(request.app["archiver_url"]) / "pgp_keys"
    async with request.app["http_client_session"].get(url=url) as resp:
        if resp.status != 200:
            raise Exception("unexpected response")
        pgp_keys = await resp.json()
    if not pgp_keys:
        raise web.HTTPNotFound(text="The archiver has no PGP keys.")
    if request.match_info["extension"] == ".asc":
        return web.Response(
            text="\n".join(pgp_keys),
            content_type="application/pgp-keys",
        )
    return web.Response(
        body=export_pgp_keys(request.app["gpg"], pgp_keys),
        content_type="application/pgp-keys",
    )


async def handle_static_file(path, request):
    return web.FileResponse(path)


async def handle_result_file(request):
    filename = request.match_info["filename"]
    run_id = request.match_info["run_id"]
    if not re.match("^[a-z0-9-]+$", run_id) or len(run_id) < 5:
        raise web.HTTPNotFound(text=f"Invalid run run id {run_id}")
    if filename.endswith(".log") or re.match(r".*\.log\.[0-9]+", filename):
        if not re.match("^[+a-z0-9\\.]+$", filename) or len(filename) < 3:
            raise web.HTTPNotFound(text=f"No log file {filename} for run {run_id}")

        return await serve_run_log(request, run_id, filename)
    else:
        return await serve_artifact(request, run_id, filename)


async def serve_artifact(request, run_id, filename):
    if request.app["runner_url"] is None:
        raise web.HTTPServiceUnavailable(text="no runner configured")
    url = URL(request.app["runner_url"]) / "runs" / run_id / "artifacts" / filename
    try:
        async with request.app["http_client_session"].get(
            url, allow_redirects=False
        ) as resp:
            if resp.status in (301, 302, 303, 307, 308):
                raise web.HTTPTemporaryRedirect(resp.headers["Location"])
            if resp.status == 404:
                raise web.HTTPNotFound(text=f"No artifact {filename} for run {run_id}")
            if resp.status != 200:
                logging.warning(
                    "Unable to retrieve artifact %s for run %s: runner returned %d: %s",
                    filename,
                    run_id,
                    resp.status,
                    await resp.text(),
                )
                raise web.HTTPBadGateway(
                    text=f"Unable to retrieve artifact {filename} for run {run_id}"
                )
            response = web.StreamResponse(
                headers={"Content-Type": resp.headers["Content-Type"]}
            )
            if resp.content_length is not None:
                response.content_length = resp.content_length
            await response.prepare(request)
            async for chunk in resp.content.iter_chunked(64 * 1024):
                await response.write(chunk)
            await response.write_eof()
            return response
    except ClientConnectorError as e:
        logging.warning(
            "Unable to contact runner for artifact %s/%s: %s", run_id, filename, e
        )
        raise web.HTTPBadGateway(text="unable to contact runner") from e


@html_template("ready-list.html", headers={"Vary": "Cookie"})
async def handle_ready_proposals(request):
    from .pkg import generate_ready_list

    campaign = request.match_info.get("campaign")
    publish_status = request.query.get("publish_status")
    return await generate_ready_list(
        request.app["http_client_session"],
        request.app["publisher_url"],
        campaign,
        publish_status,
    )


@html_template("generic/done.html", headers={"Vary": "Cookie"})
async def handle_done_proposals(request):
    from .pkg import generate_done_list

    campaign = request.match_info.get("campaign")

    since_str = request.query.get("since")
    if since_str:
        try:
            since = datetime.fromisoformat(since_str)
        except ValueError as e:
            raise web.HTTPBadRequest(text="invalid since") from e
    else:
        since = None

    return await generate_done_list(
        request.app["http_client_session"],
        request.app["publisher_url"],
        campaign,
        since,
    )


async def handle_generic_codebase_query_redirect(request):
    # Bare /{campaign}/c?codebase=X has no route
    # of its own - the real page lives at /{campaign}/c/{codebase}/. Anyone
    # typing or bookmarking the query-string form should land on the real
    # page rather than a 404.
    codebase = request.query.get("codebase")
    if not codebase:
        raise web.HTTPBadRequest(text="no codebase specified")
    raise web.HTTPFound(
        request.app.router["generic-codebase"].url_for(
            campaign=request.match_info["campaign"], codebase=codebase
        )
    )


@html_template("generic/codebase.html", headers={"Vary": "Accept, Cookie"})
async def handle_generic_codebase(request):
    from .api import serve_run_diff
    from .common import generate_codebase_context, get_last_unabsorbed_run

    codebase = request.match_info["codebase"]
    run_id = request.match_info.get("run_id")
    if (
        mimeparse.best_match(
            ["text/x-diff", "text/html"], request.headers.get("Accept", "*/*")
        )
        == "text/x-diff"
    ):
        if run_id is None:
            async with request.app.database.acquire() as conn:
                run = await get_last_unabsorbed_run(
                    conn, codebase, request.match_info["campaign"]
                )
            if run is None:
                raise web.HTTPNotFound(text=f"no runs for {codebase}")
            run_id = run["id"]
        return await serve_run_diff(request, run_id)
    return await generate_codebase_context(
        request.app.database,
        request.app["config"],
        request.match_info["campaign"],
        request.app["http_client_session"],
        request.app["differ_url"],
        request.app["vcs_managers"],
        codebase,
        aiozipkin.request_span(request),
        run_id,
        publisher_url=request.app["publisher_url"],
        runner_url=request.app["runner_url"],
    )


@aiohttp_jinja2.template("repo-list.html")
async def handle_repo_list(request):
    vcs_name = request.match_info["vcs"]
    try:
        vcs = request.app["vcs_managers"][vcs_name]
    except KeyError:
        raise web.HTTPNotFound() from None
    else:
        url = vcs.base_url
    async with request.app["http_client_session"].get(
        url, headers={"Accept": "application/json"}
    ) as resp:
        return {"vcs": vcs_name, "repositories": await resp.json()}


@private_routes.get("/health", name="health")
async def handle_health(request):
    return web.Response(text="ok")


async def process_webhook(request):
    urls = []
    codebases: dict[str, str] = {}
    async for name, branch_url, known in parse_webhook(
        request,
        request.app["http_client_session"],
        request.app["runner_url"],
    ):
        urls.append(branch_url)
        if name is not None and not known:
            codebases[name] = branch_url

    async with request.app.database.acquire() as conn:
        publishable = {
            codebase: await state.iter_publishable_campaigns(conn, codebase)
            for codebase in codebases
        }

    rescheduled = {
        codebase: campaigns for codebase, campaigns in publishable.items() if campaigns
    }
    if rescheduled and request.app["runner_url"] is None:
        raise web.HTTPServiceUnavailable(text="no runner configured")
    for codebase, campaigns in rescheduled.items():
        for campaign in campaigns:
            try:
                async with request.app["http_client_session"].post(
                    URL(request.app["runner_url"]) / "schedule",
                    json={
                        "campaign": campaign,
                        "codebase": codebase,
                        "requester": f"Push hook for {codebases[codebase]}",
                        "bucket": "hook",
                    },
                    allow_redirects=False,
                ) as resp:
                    if not 200 <= resp.status < 300:
                        raise web.HTTPBadGateway(text="runner scheduling failed")
            except (ClientError, TimeoutError) as e:
                raise web.HTTPBadGateway(text="runner scheduling failed") from e

    return web.json_response({"rescheduled": rescheduled, "urls": urls})


@routes.post("/webhook", name="webhook")
@routes.get("/webhook", name="webhook-help")
async def handle_webhook(request):
    if request.content_type not in (
        "application/json",
        "application/x-www-form-urlencoded",
    ):
        text = await render_template_for_request("webhook.html", request, {})
        return web.Response(
            content_type="text/html",
            text=text,
        )
    return await process_webhook(request)


def site_root_of(external_url: URL) -> str:
    """Return the path on external_url's host that the site is served under."""
    if not external_url.absolute:
        raise ValueError(f"external URL {external_url} has no host")
    root = external_url.raw_path.rstrip("/")
    # The templates put it into links and scripts as it is.
    if not re.fullmatch(r"(/[A-Za-z0-9._~-]+)*", root):
        raise ValueError(f"unsupported path in external URL {external_url}")
    return root


async def create_app(
    config: Config,
    *,
    minified: bool = False,
    external_url: Optional[str] = None,
    debugtoolbar=None,
    runner_url: Optional[str] = None,
    publisher_url: Optional[str] = None,
    archiver_url: Optional[str] = None,
    vcs_managers: Optional[dict[str, VcsManager]] = None,
    differ_url: Optional[str] = None,
    listen_address: Optional[str] = None,
    port: Optional[int] = None,
    redis=None,
):
    if minified:
        minified_prefix = ""
    else:
        minified_prefix = "min."

    trailing_slash_redirect = normalize_path_middleware(append_slash=True)
    app = web.Application(
        middlewares=[
            metrics_middleware,
            trailing_slash_redirect,
            state.asyncpg_error_middleware,
        ],
        # The reverse proxy limits body sizes.
        client_max_size=0,
    )
    aiohttp_jinja2.setup(
        app,
        loader=template_loader,
        enable_async=True,
        autoescape=select_autoescape(["html", "xml"]),
    )
    jinja_env = aiohttp_jinja2.get_env(app)
    jinja_env.globals.update(TEMPLATE_ENV)
    if external_url:
        root = site_root_of(URL(external_url))
        app["external_url"] = URL(external_url).with_path(root + "/", encoded=True)
    else:
        root = ""
        app["external_url"] = None
    app["site_root"] = jinja_env.globals["site_root"] = root
    app.router.add_routes(routes)
    private_app = web.Application(
        middlewares=[
            metrics_middleware,
            trailing_slash_redirect,
            state.asyncpg_error_middleware,
        ]
    )
    private_app.router.add_routes(private_routes)

    metrics_route = private_app.router.add_get("/metrics", metrics, name="metrics")

    app["topic_notifications"] = Topic("notifications")
    ws_notifications_route = app.router.add_get(
        "/ws/notifications",
        functools.partial(pubsub_handler, app["topic_notifications"]),  # type: ignore
        name="ws-notifications",
    )

    endpoint = aiozipkin.create_endpoint("janitor.site", ipv4=listen_address, port=port)
    if config.zipkin_address:
        tracer = await aiozipkin.create(
            config.zipkin_address, endpoint, sample_rate=0.1
        )
    else:
        tracer = await aiozipkin.create_custom(endpoint)
    trace_configs = [aiozipkin.make_trace_config(tracer)]

    aiozipkin.setup(private_app, tracer, skip_routes=[metrics_route])
    aiozipkin.setup(app, tracer, skip_routes=[ws_notifications_route])

    async def persistent_session(app):
        app["http_client_session"] = session = ClientSession(
            trace_configs=trace_configs
        )
        yield
        await session.close()

    app.cleanup_ctx.append(persistent_session)

    if publisher_url or archiver_url:
        setup_gpg(app)

    if redis is not None:
        app["redis"] = redis
    else:
        setup_redis(app)

    listeners: list[asyncio.Task] = []

    async def start_pubsub_forwarder(app):
        def forward(name, msg):
            data = json.loads(msg["data"])
            if name == "queue":
                for entry in data.get("processing", []):
                    hide_private_worker_links(entry)
                app["runner_status"] = data
            app["topic_notifications"].publish([name, data])

        async def forward_redis(app, name):
            async def reconnect(e: BaseException, pubsub) -> None:
                # redis-py reconnects and subscribes again on the next read.
                if not isinstance(e, (RedisConnectionError, RedisTimeoutError)):
                    raise e
                logging.warning("Redis %s subscription lost: %s", name, e)
                await asyncio.sleep(5)

            async with app["redis"].pubsub(ignore_subscribe_messages=True) as ch:
                await ch.subscribe(name, **{name: functools.partial(forward, name)})
                await ch.run(exception_handler=reconnect)

        for name, title in [
            ("publish", "publisher publish listening"),
            ("merge-proposal", "merge proposal listening"),
            ("queue", "queue listening"),
            ("result", "result listening"),
        ]:
            listeners.append(create_background_task(forward_redis(app, name), title))

    async def stop_pubsub_forwarder(app):
        for listener in listeners:
            listener.cancel()
        await asyncio.gather(*listeners, return_exceptions=True)

    app.on_startup.append(start_pubsub_forwarder)
    app.on_shutdown.append(stop_pubsub_forwarder)

    for path, templatename in [
        ("/", "index"),
        ("/about", "about"),
    ]:
        app.router.add_get(
            path,
            functools.partial(handle_simple, templatename + ".html"),
            name=templatename,
        )
    CAMPAIGN_REGEX = "|".join(
        [re.escape(campaign.name) for campaign in config.campaign]
    )
    app.router.add_get(
        f"/{{campaign:{CAMPAIGN_REGEX}}}/merge-proposals",
        handle_merge_proposals,
        name="campaign-merge-proposals",
    )
    app.router.add_get(
        f"/{{campaign:{CAMPAIGN_REGEX}}}/merge-proposal",
        handle_merge_proposal,
        name="campaign-merge-proposal",
    )
    app.router.add_get(
        f"/{{campaign:{CAMPAIGN_REGEX}}}/ready",
        handle_ready_proposals,
        name="campaign-ready",
    )
    app.router.add_get(
        f"/{{campaign:{CAMPAIGN_REGEX}}}/done",
        handle_done_proposals,
        name="campaign-done",
    )

    from .cupboard import register_cupboard_endpoints

    register_cupboard_endpoints(
        app,
        config=config,
        publisher_url=publisher_url,
        runner_url=runner_url,
        trace_configs=trace_configs,
    )
    app.router.add_get(
        "/{campaign:"
        + CAMPAIGN_REGEX
        + "}/pkg/{pkg:"
        + CODEBASE_REGEX
        + "}/{run_id}/{filename:.+}",
        handle_result_file,
        name="result-file",
    )
    app.router.add_get(
        "/{campaign:" + CAMPAIGN_REGEX + "}/",
        handle_generic_start,
        name="generic-start",
    )
    app.router.add_get(
        "/{campaign:" + CAMPAIGN_REGEX + "}/candidates",
        handle_generic_candidates,
        name="generic-candidates",
    )
    app.router.add_get(
        "/{campaign:" + CAMPAIGN_REGEX + "}/c",
        handle_generic_codebase_query_redirect,
        name="generic-codebase-query-redirect",
    )
    app.router.add_get(
        "/{campaign:" + CAMPAIGN_REGEX + "}/c/{codebase}/",
        handle_generic_codebase,
        name="generic-codebase",
    )
    app.router.add_get(
        "/{campaign:" + CAMPAIGN_REGEX + "}/c/{codebase}/{run_id}",
        handle_generic_codebase,
        name="generic-run",
    )
    for entry in os.scandir(os.path.join(os.path.dirname(__file__), "_static")):
        app.router.add_get(
            f"/_static/{entry.name}",
            functools.partial(handle_static_file, entry.path),
        )
    app.router.add_static(
        "/_static/images/datatables", "/usr/share/javascript/jquery-datatables/images"
    )
    for name, kind, basepath in [
        ("chart", "js", "/usr/share/javascript/chart.js/Chart"),
        ("chart", "css", "/usr/share/javascript/chart.js/Chart"),
        ("jquery", "js", "/usr/share/javascript/jquery/jquery"),
        (
            "jquery.typeahead",
            "js",
            "/usr/share/javascript/jquery-typeahead/jquery.typeahead",
        ),
        (
            "jquery.datatables",
            "js",
            "/usr/share/javascript/jquery-datatables/jquery.dataTables",
        ),
        ("moment", "js", "/usr/share/javascript/moment/moment"),
    ]:
        if not os.path.exists(basepath + "." + kind):
            continue
        app.router.add_get(
            f"/_static/{name}.{kind}",
            functools.partial(
                handle_static_file, f"{basepath}.{minified_prefix}{kind}"
            ),
        )
    from .api import create_app as create_api_app

    async def handle_post_root(request):
        if is_webhook_request(request):
            return await process_webhook(request)
        raise web.HTTPMethodNotAllowed(method="POST", allowed_methods=["GET", "HEAD"])

    app["runner_url"] = runner_url
    app["archiver_url"] = archiver_url
    app["differ_url"] = differ_url
    app["publisher_url"] = URL(publisher_url) if publisher_url else None
    app["vcs_managers"] = vcs_managers

    if vcs_managers is not None:
        if hasattr(vcs_managers.get("bzr"), "base_url"):
            app.router.add_get("/{vcs:bzr}/", handle_repo_list, name="repo-list-bzr")

        if hasattr(vcs_managers.get("git"), "base_url"):
            app.router.add_get("/{vcs:git}/", handle_repo_list, name="repo-list-git")

    if archiver_url:
        app.router.add_get(
            r"/archive-keyring{extension:(\.asc|\.gpg)}",
            handle_archive_keyring,
            name="archive-keyring",
        )

    if publisher_url:
        app.router.add_get("/credentials", handle_credentials, name="credentials")
        app.router.add_get(
            r"/pgp_keys{extension:(\.asc)?}", handle_pgp_keys, name="pgp-keys"
        )
        app.router.add_get("/ssh_keys", handle_ssh_keys, name="ssh-keys")

    setup_postgres(app)

    app["config"] = config

    setup_artifact_manager(app)
    setup_openid(
        app, config.oauth2_provider.base_url if config.oauth2_provider else None
    )
    setup_api_tokens(app)
    app.router.add_post("/", handle_post_root, name="root-post")

    app.add_subapp(
        "/api",
        create_api_app(
            publisher_url=publisher_url,
            runner_url=runner_url,  # type: ignore
            vcs_managers=vcs_managers,
            differ_url=differ_url,
            config=config,
            external_url=(
                app["external_url"].join(URL("api")) if app["external_url"] else None
            ),
            trace_configs=trace_configs,
        ),
    )
    import aiohttp_apispec

    app.router.add_static(
        "/static/swagger",
        os.path.join(os.path.dirname(aiohttp_apispec.__file__), "static"),
    )

    if debugtoolbar:
        import aiohttp_debugtoolbar

        logging.info("Debug toolbar enabled for %s", debugtoolbar)

        # install aiohttp_debugtoolbar
        aiohttp_debugtoolbar.setup(app, hosts=debugtoolbar)

    setup_logfile_manager(app)
    if root:
        # aiohttp only applies the request size limit of the outer app.
        site = web.Application(client_max_size=0)
        site.add_subapp(root, app)
        return private_app, site
    return private_app, app


async def main_async(argv=None):
    import argparse

    from janitor.config import read_config

    parser = argparse.ArgumentParser(
        prog="janitor.site.simple",
        formatter_class=argparse.ArgumentDefaultsHelpFormatter,
    )
    parser.add_argument("--port", type=int, help="Listen port", default=8080)
    parser.add_argument(
        "--public-port",
        type=int,
        help="Public listen port for a reverse proxy",
        default=8090,
    )
    parser.add_argument("--host", type=str, help="Listen address", default="127.0.0.1")
    parser.add_argument(
        "--config", type=str, default="janitor.conf", help="Path to configuration"
    )
    parser.add_argument(
        "--archiver-url",
        type=str,
        default="http://localhost:9914/",
        help="URL for archiver",
    )
    parser.add_argument(
        "--differ-url",
        type=str,
        default="http://localhost:9920/",
        help="URL for differ",
    )
    parser.add_argument(
        "--external-url",
        type=str,
        default=None,
        help="External URL. The site serves its pages under the path of this URL.",
    )
    parser.add_argument(
        "--publisher-url",
        type=str,
        default="http://localhost:9912/",
        help="URL for publisher",
    )
    parser.add_argument(
        "--runner-url",
        type=str,
        default="http://localhost:9911/",
        help="URL for runner",
    )
    parser.add_argument(
        "--debugtoolbar",
        type=str,
        action="append",
        help="IP to allow debugtoolbar queries from",
    )
    parser.add_argument(
        "--gcp-logging", action="store_true", help="Use Google cloud logging"
    )
    parser.add_argument(
        "--debug",
        action="store_true",
        help="Show debug output (plus avoid minified JS)",
    )

    args = parser.parse_args(argv)

    if args.gcp_logging:
        import google.cloud.logging

        client = google.cloud.logging.Client()
        client.get_default_handler()
        client.setup_logging()
    elif args.debug:
        logging.basicConfig(level=logging.DEBUG)
    else:
        logging.basicConfig(level=logging.INFO)

    try:
        with open(args.config) as f:
            config = read_config(f)
    except FileNotFoundError:
        parser.error(f"config path {args.config} does not exist")
    for setting in ("campaign", "artifact_location", "redis_location"):
        if not getattr(config, setting):
            sys.exit(f"{args.config} has no {setting}")

    private_app, public_app = await create_app(
        config,
        minified=args.debug,
        external_url=args.external_url,
        debugtoolbar=args.debugtoolbar,
        runner_url=args.runner_url,
        archiver_url=args.archiver_url,
        publisher_url=args.publisher_url,
        vcs_managers=get_vcs_managers_from_config(config),
        differ_url=args.differ_url,
        listen_address=args.host,
        port=args.port,
    )

    private_runner = web.AppRunner(private_app, handle_signals=True)
    public_runner = web.AppRunner(public_app)
    await private_runner.setup()
    await public_runner.setup()

    try:
        site = web.TCPSite(private_runner, args.host, port=args.port)
        await site.start()
        logging.info("Admin API listening on %s:%s", args.host, args.port)

        site = web.TCPSite(public_runner, args.host, port=args.public_port)
        await site.start()
        logging.info(
            "Public website and API listening on %s:%s", args.host, args.public_port
        )

        while True:
            await asyncio.sleep(3600)
    finally:
        await public_runner.cleanup()
        await private_runner.cleanup()


def main():
    import uvloop

    asyncio.set_event_loop_policy(uvloop.EventLoopPolicy())
    sys.exit(asyncio.run(main_async(sys.argv[1:])))


if __name__ == "__main__":
    main()
