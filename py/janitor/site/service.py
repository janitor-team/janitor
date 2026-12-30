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

"""What the site and the cupboard services have in common."""

import asyncio
import functools
import logging
import os
import re
import sys
from argparse import ArgumentParser, Namespace
from collections.abc import Iterable
from typing import Optional

import aiohttp_jinja2
from aiohttp import web
from aiohttp.web_middlewares import normalize_path_middleware
from aiohttp_openmetrics import metrics, metrics_middleware
from yarl import URL

from .. import state
from ..config import Config, read_config
from . import DEFAULT_SITE_TITLE

private_routes = web.RouteTableDef()


@private_routes.get("/ready", name="ready")
async def handle_ready(request):
    return web.Response(text="ok")


@private_routes.get("/health", name="health")
async def handle_health(request):
    return web.Response(text="ok")


def create_private_app() -> web.Application:
    app = web.Application(
        middlewares=[
            metrics_middleware,
            normalize_path_middleware(append_slash=True),
            state.asyncpg_error_middleware,
        ]
    )
    app.router.add_routes(private_routes)
    app.router.add_get("/metrics", metrics, name="metrics")
    return app


def setup_site_root(app: web.Application, external_url: Optional[str]) -> None:
    """Set the external URL of app, and the path its pages are served under."""
    if external_url:
        url = URL(external_url)
        if not url.absolute:
            raise ValueError(f"external URL {url} has no host")
        root = url.raw_path.rstrip("/")
        # The templates put it into links and scripts as it is.
        if not re.fullmatch(r"(/[A-Za-z0-9._~-]+)*", root):
            raise ValueError(f"unsupported path in external URL {url}")
        app["external_url"] = url.with_path(root + "/", encoded=True)
    else:
        root = ""
        app["external_url"] = None
    app["site_root"] = aiohttp_jinja2.get_env(app).globals["site_root"] = root


def mount_under_site_root(app: web.Application) -> web.Application:
    """Return app, or an app that serves it under its site root."""
    if not app["site_root"]:
        return app
    # aiohttp only applies the request size limit of the outer app.
    site = web.Application(client_max_size=0)
    site.add_subapp(app["site_root"], app)
    return site


async def handle_static_file(path, request):
    return web.FileResponse(path)


def setup_static(app: web.Application, *, minified: bool = False) -> None:
    import aiohttp_apispec

    minified_prefix = "" if minified else "min."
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
    app.router.add_static(
        "/static/swagger",
        os.path.join(os.path.dirname(aiohttp_apispec.__file__), "static"),
    )


def add_service_arguments(
    parser: ArgumentParser, *, port: int, public_port: int
) -> None:
    parser.add_argument("--port", type=int, help="Listen port", default=port)
    parser.add_argument(
        "--public-port",
        type=int,
        help="Public listen port for a reverse proxy",
        default=public_port,
    )
    parser.add_argument("--host", type=str, help="Listen address", default="127.0.0.1")
    parser.add_argument(
        "--config", type=str, default="janitor.conf", help="Path to configuration"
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
        help="External URL. The pages are served under the path of this URL.",
    )
    parser.add_argument(
        "--site-title",
        type=str,
        default=DEFAULT_SITE_TITLE,
        help="Name of this instance, as shown in page titles and navigation",
    )
    parser.add_argument(
        "--git-url",
        type=str,
        default=None,
        help="Public URL of the git store, if not git/ under the external URL",
    )
    parser.add_argument(
        "--internal-git-url",
        type=str,
        default=None,
        help="URL that codebases in the git store have; shown as the public one",
    )
    parser.add_argument(
        "--publisher-url",
        type=str,
        default="http://localhost:9912/",
        help="URL for publisher; empty if there is none",
    )
    parser.add_argument(
        "--runner-url",
        type=str,
        default="http://localhost:9911/",
        help="URL for runner",
    )
    parser.add_argument(
        "--gcp-logging", action="store_true", help="Use Google cloud logging"
    )
    parser.add_argument(
        "--debug",
        action="store_true",
        help="Show debug output (plus avoid minified JS)",
    )


def setup_logging(args: Namespace) -> None:
    if args.gcp_logging:
        import google.cloud.logging

        client = google.cloud.logging.Client()
        client.get_default_handler()
        client.setup_logging()
    elif args.debug:
        logging.basicConfig(level=logging.DEBUG)
    else:
        logging.basicConfig(level=logging.INFO)


def load_config(
    parser: ArgumentParser, args: Namespace, required: Iterable[str]
) -> Config:
    """Read the configuration, and exit if one of the required settings is unset."""
    try:
        with open(args.config) as f:
            config = read_config(f)
    except FileNotFoundError:
        parser.error(f"config path {args.config} does not exist")
    for setting in required:
        if not getattr(config, setting):
            sys.exit(f"{args.config} has no {setting}")
    return config


async def serve(
    args: Namespace, private_app: web.Application, public_app: web.Application
) -> None:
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
