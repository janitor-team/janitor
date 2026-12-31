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
import html
import logging
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from typing import Optional

from aiohttp import ClientConnectorError, ClientResponse, ContentTypeError, web
from jinja2 import PackageLoader
from yarl import URL

from janitor import utcnow
from janitor.vcs import RemoteBzrVcsManager, RemoteGitVcsManager

BUG_ERROR_RESULT_CODES = [
    "worker-failure",
    "worker-exception",
    "worker-clone-incomplete-read",
    "worker-clone-malformed-transform",
    "chroot-not-found",
    "missing-dependency",
    "session-missing-binary",
    "worker-killed",
]


TRANSIENT_ERROR_RESULT_CODES = [
    "cancelled",
    "aborted",
    "install-deps-file-fetch-failure",
    "apt-get-update-file-fetch-failure",
    "build-failed-stage-apt-get-update",
    "build-failed-stage-apt-get-dist-upgrade",
    "build-failed-stage-explain-bd-uninstallable",
    "502-bad-gateway",
    "worker-502-bad-gateway",
    "build-failed-stage-create-session",
    "apt-get-update-missing-release-file",
    "no-space-on-device",
    "worker-killed",
    "too-many-requests",
    "check-space-insufficient-disk-space",
    "worker-resume-branch-unavailable",
    "worker-timeout",
    "worker-clone-bad-gateway",
    "worker-clone-temporary-transport-error",
    "push-failed",
    "push-bad-gateway",
    "testbed-chroot-disappeared",
    "apt-file-fetch-failure",
    "pull-rate-limited",
    "session-setup-failure",
    "apt-repository-setup-failure",
    "vcs-up-to-date-check-failed",
    "run-disappeared",
    "branch-temporarily-unavailable",
]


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


def json_chart_data(max_age=None):
    if max_age is not None:
        headers = {"Cache-Control": f"max-age={max_age}"}
    else:
        headers = {}

    def decorator(fn):
        async def handle(request):
            async with request.app.database.acquire() as conn:
                return web.json_response(await fn(request, conn), headers=headers)

        return handle

    return decorator


def update_vars_from_request(vs, request):
    vs["is_admin"] = is_admin(request)
    vs["is_qa_reviewer"] = is_qa_reviewer(request)
    vs["has_publisher"] = bool(request.app.get("publisher_url"))
    vs["is_publisher"] = vs["has_publisher"] and is_publisher(request)
    vs["user"] = request["user"]
    vs["rel_url"] = request.rel_url
    vs["all_campaigns"] = [c.name for c in request.app["config"].campaign]
    vs["openid_configured"] = bool(
        request.app.get("openid_config") or request.app.get("login_on_site")
    )

    def url_for(name, **kwargs):
        return request.app.router[name].url_for(**kwargs)

    vs["url_for"] = url_for

    external_url = request.config_dict["external_url"]
    if external_url is not None:
        vs["url"] = external_url.join(request.rel_url)
        vcs_base_url = external_url
    else:
        vs["url"] = request.url
        vcs_base_url = request.url.with_path("/")
    # RemoteGitVcsManager.get_repository_url() does a raw Url::join(codebase)
    # on this base - without a trailing slash, join() replaces the last path
    # segment ("git") instead of appending to it, silently dropping it from
    # every URL this manager builds.
    git_url = request.config_dict["git_url"] or str(vcs_base_url / "git")
    git_url = git_url.rstrip("/") + "/"
    vs["git_vcs_manager"] = RemoteGitVcsManager(git_url)
    internal_git_url = request.config_dict.get("internal_git_url")

    def public_vcs_url(url):
        """Return the public URL for a branch that may be in our git store."""
        if url and internal_git_url:
            base = internal_git_url.rstrip("/") + "/"
            if url.startswith(base):
                return git_url + url[len(base) :]
        return url

    vs["public_vcs_url"] = public_vcs_url
    bzr_url = request.config_dict.get("bzr_url") or str(vcs_base_url / "bzr")
    vs["bzr_vcs_manager"] = RemoteBzrVcsManager(bzr_url.rstrip("/") + "/")
    vs["config"] = request.app["config"]


def format_duration(duration):
    weeks = duration.days // 7
    days = duration.days % 7
    if weeks > 0:
        return f"{weeks}w{days}d"
    if duration.days > 0:
        return f"{duration.days}d{duration.seconds // (60 * 60)}h"
    hours = duration.seconds // (60 * 60)
    seconds = duration.seconds % (60 * 60)
    minutes = seconds // 60
    seconds %= 60
    if hours:
        return f"{hours}h{minutes}m"
    if minutes:
        return f"{minutes}m{seconds}s"
    return f"{seconds}s"


def format_timestamp(ts):
    return ts.isoformat(timespec="minutes")


template_loader = PackageLoader("janitor.site")


def highlight_diff(diff):
    from pygments import highlight
    from pygments.formatters import HtmlFormatter
    from pygments.lexers.diff import DiffLexer

    return highlight(diff, DiffLexer(stripnl=False), HtmlFormatter())


def classify_result_code(result_code, transient: Optional[bool]):
    if result_code in ("success", "nothing-to-do", "nothing-new-to-do"):
        return result_code
    if result_code in BUG_ERROR_RESULT_CODES:
        return "bug"
    if transient is None:
        transient = result_code in TRANSIENT_ERROR_RESULT_CODES
    if transient:
        return "transient-failure"
    return "failure"


class DebdiffRetrievalError(Exception):
    """Error occurred while retrieving debdiff."""


def format_debdiff_error(error: Exception) -> str:
    return f"Error retrieving debdiff: {html.escape(str(error))}"


class BuildDiffUnavailable(Exception):
    """The build diff is not available."""

    def __init__(
        self,
        unavailable_run_id,
        reason: Optional[str] = None,
        message: Optional[str] = None,
    ) -> None:
        self.unavailable_run_id = unavailable_run_id
        self.reason = reason
        self.message = message


class RunWithoutArtifacts(DebdiffRetrievalError):
    """The run did not succeed, so it has no artifacts to diff."""


async def get_archive_diff(
    client, differ_url, run_id, unchanged_run_id, kind, accept=None, filter_boring=False
):
    """Retrieve a diff between the binaries of two runs.

    If unchanged_run_id is None, the differ diffs run_id against the
    unchanged build of its base revision.
    """
    if kind not in ("debdiff", "diffoscope"):
        raise DebdiffRetrievalError(f"invalid diff kind {kind!r}")
    if unchanged_run_id is None:
        url = URL(differ_url) / kind / run_id
    else:
        url = URL(differ_url) / kind / unchanged_run_id / run_id
    params = {
        "jquery_url": "/_static/jquery.js",
    }
    if filter_boring:
        params["filter_boring"] = "yes"
    headers = {}
    if accept:
        headers["Accept"] = ", ".join(accept) if isinstance(accept, list) else accept
    try:
        async with client.get(url, params=params, headers=headers) as resp:
            if resp.status == 200:
                return await resp.read(), resp.content_type
            elif resp.status == 404:
                try:
                    body = await resp.json()
                except ContentTypeError as e:
                    raise DebdiffRetrievalError(
                        "Unable to get debdiff: %s" % await resp.text()
                    ) from e
                raise BuildDiffUnavailable(
                    resp.headers.get("unavailable_run_id"),
                    reason=body.get("reason"),
                    message=body.get("message"),
                )
            elif resp.status == 406:
                raise web.HTTPNotAcceptable(text=await resp.text())
            elif resp.status == 422:
                raise RunWithoutArtifacts(await resp.text())
            else:
                raise DebdiffRetrievalError(
                    "Unable to get debdiff: %s" % await resp.text()
                )
    except ClientConnectorError as e:
        raise DebdiffRetrievalError(str(e)) from e


async def forward_backend_status(
    resp: ClientResponse, statuses: tuple[int, ...] = (400, 404)
) -> None:
    """Forward a backend response as an HTTPException, when its status is listed."""
    if resp.status not in statuses:
        return
    body = await resp.read()
    exc_cls = type(
        f"HTTPBackend{resp.status}",
        (web.HTTPError,),
        {"status_code": resp.status},
    )
    exc = exc_cls(content_type=resp.content_type)
    exc.body = body
    raise exc


@asynccontextmanager
async def open_run_log(
    request: web.Request, run_id: str, filename: str, method: str = "GET"
) -> AsyncIterator[ClientResponse]:
    """Request a log file of a run from the runner."""
    if request.app["runner_url"] is None:
        raise web.HTTPServiceUnavailable(text="no runner configured")
    url = URL(request.app["runner_url"]) / "log" / run_id / filename
    try:
        async with request.app["http_client_session"].request(method, url) as resp:
            await forward_backend_status(resp)
            if resp.status != 200:
                logging.warning(
                    "Unable to read log %s for run %s: runner returned %d: %s",
                    filename,
                    run_id,
                    resp.status,
                    await resp.text(),
                )
                raise web.HTTPBadGateway(
                    text=f"Unable to read log file {filename} for run {run_id}"
                )
            yield resp
    except ClientConnectorError as e:
        logging.warning(
            "Unable to contact runner for log %s/%s: %s", run_id, filename, e
        )
        raise web.HTTPBadGateway(text="unable to contact runner") from e


async def read_run_log(request: web.Request, run_id: str, filename: str) -> bytes:
    """Read a log file of a run from the runner."""
    async with open_run_log(request, run_id, filename) as resp:
        return await resp.read()


async def stream_body(
    request: web.Request, response: web.StreamResponse, resp: ClientResponse
) -> None:
    """Send response with the body of resp, or just its headers for HEAD."""
    await response.prepare(request)
    if request.method != "HEAD":
        async for chunk in resp.content.iter_chunked(64 * 1024):
            await response.write(chunk)
    await response.write_eof()


async def serve_run_log(
    request: web.Request, run_id: str, filename: str
) -> web.StreamResponse:
    """Serve a log file of a run, as retrieved from the runner."""
    async with open_run_log(request, run_id, filename, method=request.method) as resp:
        response = web.StreamResponse()
        response.content_type = "text/plain"
        response.charset = "utf-8"
        response.content_length = resp.content_length
        await stream_body(request, response, resp)
        return response


def is_admin(request: web.Request) -> bool:
    if not request["user"]:
        return False
    oauth2_provider = request.app["config"].oauth2_provider
    if oauth2_provider is None:
        return False
    admin_group = oauth2_provider.admin_group
    if admin_group is None:
        return True
    return admin_group in request["user"]["groups"]


def is_qa_reviewer(request: web.Request) -> bool:
    if not request["user"]:
        return False
    oauth2_provider = request.app["config"].oauth2_provider
    if oauth2_provider is None:
        return False
    qa_reviewer_group = oauth2_provider.qa_reviewer_group
    if qa_reviewer_group is None:
        return True
    return qa_reviewer_group in request["user"]["groups"]


def is_publisher(request: web.Request) -> bool:
    if not request["user"]:
        return False
    oauth2_provider = request.app["config"].oauth2_provider
    if oauth2_provider is None:
        return False
    publisher_group = oauth2_provider.publisher_group
    if publisher_group is None:
        return True
    return publisher_group in request["user"]["groups"]


def check_admin(request: web.Request) -> None:
    check_logged_in(request)
    if not is_admin(request):
        raise web.HTTPUnauthorized()


def check_logged_in(request: web.Request) -> None:
    if not request["user"]:
        if request.headers.get("Sec-Fetch-Mode") == "navigate":
            login = URL("/login")
            # Login can only go back with a GET, so a POST returns to the form's page.
            if request.method in ("GET", "HEAD"):
                url = (request.config_dict["external_url"] or request.url).join(
                    request.rel_url
                )
                raise web.HTTPFound(login.with_query(url=str(url)))
            if "Referer" in request.headers:
                login = login.with_query(url=request.headers["Referer"])
            # 303, so the browser fetches the login page with a GET.
            raise web.HTTPSeeOther(login)
        raise web.HTTPUnauthorized()


def hide_private_worker_links(entry):
    if not worker_link_is_global(entry.get("worker_link")):
        entry["worker_link"] = None
    backchannel = entry.get("backchannel") or {}
    if "my_url" in backchannel and not worker_link_is_global(backchannel["my_url"]):
        backchannel["my_url"] = None
    return entry


def worker_link_is_global(url):
    import ipaddress
    from urllib.parse import urlparse

    if not url:
        return False
    parsed_url = urlparse(url)
    if not parsed_url.hostname:
        return False
    try:
        return ipaddress.ip_address(parsed_url.hostname).is_global
    except ValueError:
        # Assume yes
        return True


DEFAULT_SITE_TITLE = "Janitor"

TEMPLATE_ENV = {
    "site_title": DEFAULT_SITE_TITLE,
    "utcnow": utcnow,
    "enumerate": enumerate,
    "format_duration": format_duration,
    "format_timestamp": format_timestamp,
    "highlight_diff": highlight_diff,
    "classify_result_code": classify_result_code,
    "URL": URL,
    "worker_link_is_global": worker_link_is_global,
}
