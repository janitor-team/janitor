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

"""Serve the cupboard."""

import asyncio
import sys
from argparse import ArgumentParser, ArgumentTypeError
from typing import Optional

import aiohttp_jinja2
from aiohttp import web
from aiohttp_openmetrics import metrics_middleware
from yarl import URL

from ... import state, tracing
from ...config import Config
from .. import DEFAULT_SITE_TITLE, TEMPLATE_ENV
from ..openid import openid_middleware
from ..service import (
    add_service_arguments,
    create_private_app,
    load_config,
    serve,
    setup_logging,
    setup_static,
)
from ..setup import (
    setup_artifact_manager,
    setup_logfile_manager,
    setup_redis,
    setup_redis_listener,
)
from . import create_app

RUN_ID_PLACEHOLDER = "RUN_ID"


def create_public_app(
    config: Config,
    *,
    publisher_url: Optional[str],
    runner_url: str,
    differ_url: str,
    external_url: Optional[str] = None,
    git_url: Optional[str] = None,
    internal_git_url: Optional[str] = None,
    bzr_url: Optional[str] = None,
    minified: bool = False,
    redis=None,
    site_title: str = DEFAULT_SITE_TITLE,
    evaluate_url: Optional[URL] = None,
    review_instructions_url: Optional[str] = None,
) -> web.Application:
    app = create_app(
        config=config,
        publisher_url=publisher_url,
        runner_url=runner_url,
        differ_url=differ_url,
        git_url=git_url,
        evaluate_url=evaluate_url,
    )
    app["review_instructions_url"] = review_instructions_url
    aiohttp_jinja2.get_env(app).globals.update(TEMPLATE_ENV, site_title=site_title)
    app.middlewares.insert(0, metrics_middleware)
    app.middlewares.insert(0, openid_middleware)
    app.middlewares.append(state.asyncpg_error_middleware)
    app["external_url"] = URL(external_url) if external_url else None
    app["internal_git_url"] = internal_git_url
    app["bzr_url"] = bzr_url
    # The site, on the same host, serves /login and shares its sessions.
    app["login_on_site"] = bool(
        config.oauth2_provider and config.oauth2_provider.base_url
    )
    tracing.setup("janitor.cupboard", config.otlp_endpoint)

    if redis is not None:
        app["redis"] = redis
    else:
        setup_redis(app)

    # A started app is frozen, so update the status in place.
    app["runner_status"] = {}

    def update_runner_status(name, data):
        app["runner_status"].clear()
        app["runner_status"].update(data)

    setup_redis_listener(app, ["queue"], update_runner_status)
    setup_artifact_manager(app)
    setup_logfile_manager(app)
    setup_static(app, minified=minified)
    return app


def parse_evaluate_url(value: str) -> URL:
    if RUN_ID_PLACEHOLDER not in value:
        raise ArgumentTypeError(f"no {RUN_ID_PLACEHOLDER} in {value!r}")
    return URL(value)


def add_arguments(parser: ArgumentParser) -> None:
    add_service_arguments(parser, port=8081, public_port=8091)
    parser.add_argument(
        "--evaluate-url",
        type=parse_evaluate_url,
        default=None,
        help="URL of the page that evaluates a run for review, with "
        f"{RUN_ID_PLACEHOLDER} in place of the run id; relative to the "
        "external URL. Defaults to the page built into the cupboard",
    )
    parser.add_argument(
        "--review-instructions-url",
        type=str,
        default=None,
        help="URL of instructions for reviewers, linked from the review page",
    )


async def main_async(argv=None):
    import argparse

    parser = argparse.ArgumentParser(
        prog="janitor-cupboard",
        formatter_class=argparse.ArgumentDefaultsHelpFormatter,
    )
    add_arguments(parser)
    args = parser.parse_args(argv)

    setup_logging(args)
    config = load_config(
        parser, args, ("campaign", "artifact_location", "redis_location")
    )
    app = create_public_app(
        config,
        publisher_url=args.publisher_url or None,
        runner_url=args.runner_url,
        differ_url=args.differ_url,
        external_url=args.external_url,
        git_url=args.git_url,
        internal_git_url=args.internal_git_url,
        bzr_url=args.bzr_url,
        minified=args.debug,
        site_title=args.site_title,
        evaluate_url=args.evaluate_url,
        review_instructions_url=args.review_instructions_url,
    )
    await serve(args, create_private_app(), app)


def main():
    import uvloop

    asyncio.set_event_loop_policy(uvloop.EventLoopPolicy())
    sys.exit(asyncio.run(main_async(sys.argv[1:])))


if __name__ == "__main__":
    main()
