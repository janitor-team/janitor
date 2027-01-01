#!/usr/bin/python3
# Copyright (C) 2021 Jelmer Vernooij <jelmer@jelmer.uk>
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


import logging
from datetime import datetime, timezone
from io import BytesIO
from typing import Optional

import asyncpg
from aiohttp import ClientConnectorError, ClientResponseError, ClientTimeout, web
from breezy.forge import Forge, UnsupportedForge, get_forge_by_hostname
from breezy.revision import NULL_REVISION
from yarl import URL

from janitor import state
from janitor._site import find_build_log_failure, find_dist_log_failure
from janitor.logs import LogRetrievalError
from janitor.queue import Queue
from janitor.site import (
    BuildDiffUnavailable,
    DebdiffRetrievalError,
    format_debdiff_error,
    get_archive_diff,
)

from ..config import Config, get_campaign_config
from ..vcs import VcsManager, VcsRequestFailed
from .ansi import render_ansi
from .common import fetch_unchanged_run, get_run_reviews

FAIL_BUILD_LOG_LEN = 15

BUILD_LOG_FILENAME = "build.log"
DIST_LOG_FILENAME = "dist.log"
WORKER_LOG_FILENAME = "worker.log"
CODEMOD_LOG_FILENAME = "codemod.log"


def primary_log_filename(primary_log):
    if primary_log is None:
        return None
    return {
        "build": BUILD_LOG_FILENAME,
        "codemod": CODEMOD_LOG_FILENAME,
        "dist": DIST_LOG_FILENAME,
        "worker": WORKER_LOG_FILENAME,
    }[primary_log]


def in_line_boundaries(i, boundaries):
    if boundaries is None:
        return True
    if boundaries[0] is not None and i < boundaries[0]:
        return False
    if boundaries[1] is not None and i > boundaries[1]:
        return False
    return True


async def get_publish_history(
    conn: asyncpg.Connection, revision: bytes
) -> asyncpg.Record:
    return await conn.fetch(
        "select mode, merge_proposal_url, description, result_code, "
        "requester, timestamp from publish where revision = $1 "
        "ORDER BY timestamp DESC",
        revision,
    )


async def read_log(logfile_manager, codebase, run_id, name):
    try:
        logfile = await logfile_manager.get_log(codebase, run_id, name)
        return await logfile.read()
    except FileNotFoundError:
        return None
    except (LogRetrievalError, PermissionError) as e:
        return str(e).encode("utf-8")


def find_apt_repository(
    config: Config,
    campaign_name: str,
    build_distribution: Optional[str] = None,
) -> Optional[str]:
    """Return the configured apt repository name for a campaign, if any."""
    matching = [
        repo.name
        for repo in config.apt_repository
        if repo.name and any(s.campaign == campaign_name for s in repo.select)
    ]
    if build_distribution and build_distribution in matching:
        return build_distribution
    return matching[0] if matching else None


def primary_log_for_failure_stage(failure_stage):
    if failure_stage == "codemod/dist":
        return "dist"
    elif failure_stage.split("/")[0] == "codemod":
        return "codemod"
    elif failure_stage.split("/")[0] == "build":
        return "build"
    else:
        return "worker"


async def generate_run_file(
    db,
    client,
    config,
    differ_url: Optional[str],
    publisher_url: Optional[str],
    logfile_manager,
    run,
    vcs_managers: dict[str, VcsManager],
    is_admin,
    span,
    runner_url: Optional[str] = None,
):
    from ..schedule import estimate_success_probability_and_duration

    kwargs = {}
    kwargs["run"] = run
    kwargs["run_id"] = run["id"]
    kwargs.update(run)
    async with db.acquire() as conn:
        if run["main_branch_revision"]:
            if runner_url is None:
                raise web.HTTPInternalServerError(text="runner_url not configured")
            with span.new_child("runner:unchanged-run"):
                kwargs["unchanged_run"] = await fetch_unchanged_run(
                    client,
                    runner_url,
                    run["codebase"],
                    run["main_branch_revision"].encode("utf-8"),
                )
        with span.new_child("sql:queue-position"):
            queue = Queue(conn)
            (queue_position, queue_wait_time) = await queue.get_position(
                run["campaign"], run["codebase"]
            )
        with span.new_child("sql:publish-history"):
            publish_history: list[asyncpg.Record]
            if run["revision"] and run["result_code"] in (
                "success",
                "nothing-new-to-do",
            ):
                publish_history = await get_publish_history(conn, run["revision"])
            else:
                publish_history = []
        with span.new_child("sql:success-probability"):
            (
                kwargs["success_probability"],
                kwargs["estimated_duration"],
                kwargs["total_previous_runs"],
            ) = await estimate_success_probability_and_duration(
                conn, run["codebase"], run["campaign"]
            )
        with span.new_child("sql:followups"):
            kwargs["followups"] = await conn.fetch(
                """SELECT \
    candidate.codebase AS codebase,
    candidate.campaign
FROM followup
LEFT JOIN candidate ON candidate.id = followup.candidate
WHERE followup.origin = $1""",
                run["id"],
            )

    if runner_url is None:
        raise web.HTTPInternalServerError(text="runner_url not configured")
    with span.new_child("runner:reviews"):
        kwargs["reviews"] = await get_run_reviews(client, runner_url, run["id"])

    kwargs["queue_wait_time"] = queue_wait_time
    kwargs["queue_position"] = queue_position
    kwargs["is_admin"] = is_admin
    kwargs["publish_history"] = publish_history

    async def publish_blockers():
        if publisher_url is None:
            return {}
        url = URL(publisher_url) / "blockers" / run["id"]
        with span.new_child("publish-blockers"):
            try:
                async with client.get(
                    url, raise_for_status=True, timeout=ClientTimeout(30)
                ) as resp:
                    return await resp.json()
            except ClientResponseError as e:
                if e.status == 404:
                    return {}
                logging.warning(
                    "Unable to retrieve publish blockers for %s: %r", run["id"], e
                )
                return {}
            except ClientConnectorError as e:
                logging.warning(
                    "Unable to retrieve publish blockers for %s: %r", run["id"], e
                )
                return {}

    kwargs["publish_blockers"] = publish_blockers

    async def show_diff(role):
        try:
            (remote_name, base_revid, revid) = state.get_result_branch(
                run["result_branches"], role
            )
        except KeyError:
            return f"No branch with role {role}"
        if base_revid == revid:
            return ""
        if run["vcs_type"] is None:
            return "Run not in VCS"
        if revid is None:
            return "Branch deleted"
        try:
            with span.new_child("vcs-diff"):
                diff = await vcs_managers[run["vcs_type"]].get_diff(
                    run["codebase"],
                    base_revid.encode("utf-8")
                    if base_revid is not None
                    else NULL_REVISION,
                    revid.encode("utf-8"),
                )
        except VcsRequestFailed as e:
            return f"Unable to retrieve diff; error {e.status or e}"
        except NotImplementedError:
            return "Unable to retrieve diff; unsupported vcs"
        return diff.decode("utf-8", "replace")

    kwargs["show_diff"] = show_diff

    async def show_debdiff():
        if run["result_code"] != "success":
            return ""
        unchanged_run = kwargs.get("unchanged_run")
        if not unchanged_run or unchanged_run["result_code"] != "success":
            return ""
        try:
            with span.new_child("archive-diff"):
                debdiff, unused_content_type = await get_archive_diff(
                    client,
                    differ_url,
                    run["id"],
                    unchanged_run["id"],
                    kind="debdiff",
                    filter_boring=True,
                    accept="text/html",
                )
                return debdiff.decode("utf-8", "replace")
        except BuildDiffUnavailable:
            return ""
        except DebdiffRetrievalError as e:
            return format_debdiff_error(e)

    kwargs["show_debdiff"] = show_debdiff
    kwargs["max"] = max
    kwargs["campaign_name"] = run["campaign"]
    try:
        kwargs["campaign"] = get_campaign_config(config, run["campaign"])
    except KeyError:
        kwargs["campaign"] = None
    kwargs["apt_repository"] = find_apt_repository(
        config, run["campaign"], run.get("build_distribution")
    )
    kwargs["resume_from"] = run["resume_from"]
    kwargs["codemod_result"] = run["result"]

    def read_file(f):
        lines = (line.decode("utf-8", "replace").rstrip("\n") for line in f)
        return list(render_ansi(lines))

    kwargs["read_file"] = read_file

    kwargs["in_line_boundaries"] = in_line_boundaries

    cache_logs = {}

    def has_log(name):
        return name in run["logfilenames"]

    async def get_log(name):
        if name not in run["logfilenames"]:
            log = None
        else:
            if name not in cache_logs:
                cache_logs[name] = await read_log(
                    logfile_manager, run["codebase"], run["id"], name
                )
            log = cache_logs[name]
        if log is None:
            return BytesIO(b"Log file missing.")
        return BytesIO(log)

    if has_log(BUILD_LOG_FILENAME):
        kwargs["build_log_name"] = BUILD_LOG_FILENAME

    if has_log(WORKER_LOG_FILENAME):
        kwargs["worker_log_name"] = WORKER_LOG_FILENAME

    if has_log(CODEMOD_LOG_FILENAME):
        kwargs["codemod_log_name"] = CODEMOD_LOG_FILENAME

    if has_log(DIST_LOG_FILENAME):
        kwargs["dist_log_name"] = DIST_LOG_FILENAME

    kwargs["get_log"] = get_log

    if run.get("failure_stage"):
        primary_log = primary_log_for_failure_stage(run["failure_stage"])
    else:
        # Legacy runs
        if run["result_code"].startswith("worker-") or run["result_code"].startswith(
            "result-"
        ):
            primary_log = "worker"
        elif has_log(BUILD_LOG_FILENAME):
            primary_log = "build"
        elif has_log(DIST_LOG_FILENAME) and run["result_code"].startswith("dist-"):
            primary_log = "dist"
        elif has_log(WORKER_LOG_FILENAME):
            primary_log = "worker"
        else:
            primary_log = None

    if run.get("failure_stage") == "assign":
        primary_log = None

    if primary_log == "dist":
        logf = await get_log(DIST_LOG_FILENAME)
        line_count, include_lines, highlight_lines = find_dist_log_failure(
            logf.read(), FAIL_BUILD_LOG_LEN
        )
        kwargs["dist_log_line_count"] = line_count
        kwargs["dist_log_include_lines"] = include_lines
        kwargs["dist_log_highlight_lines"] = highlight_lines
    elif primary_log == "build":
        kwargs["earlier_build_log_names"] = []
        i = 1
        while has_log(f"{BUILD_LOG_FILENAME}.{i}"):
            log_name = f"{BUILD_LOG_FILENAME}.{i}"
            kwargs["earlier_build_log_names"].append((i, log_name))
            i += 1

        logf = await get_log(BUILD_LOG_FILENAME)
        line_count, include_lines, highlight_lines = find_build_log_failure(
            logf.read(), FAIL_BUILD_LOG_LEN
        )
        kwargs["build_log_line_count"] = line_count
        kwargs["build_log_include_lines"] = include_lines
        kwargs["build_log_highlight_lines"] = highlight_lines

    kwargs["primary_log"] = primary_log
    kwargs["primary_log_name"] = primary_log_filename(primary_log)

    return kwargs


async def generate_done_list(
    client,
    publisher_url: str,
    campaign: Optional[str],
    since: Optional[datetime] = None,
):
    url = URL(publisher_url) / "absorbed"
    params = {}
    if campaign is not None:
        params["campaign"] = campaign
    if since is not None:
        if since.tzinfo is None:
            since = since.replace(tzinfo=timezone.utc)
        params["since"] = since.isoformat()
    async with client.get(url, params=params, raise_for_status=True) as resp:
        data = await resp.json()

    runs = []
    for entry in data["runs"]:
        run = dict(entry)
        absorbed_at = run.get("absorbed_at")
        if absorbed_at is not None:
            run["absorbed_at"] = datetime.fromisoformat(absorbed_at)
        runs.append(run)

    oldest_str = data.get("oldest")
    oldest = datetime.fromisoformat(oldest_str) if oldest_str else None
    return {"oldest": oldest, "runs": runs, "campaign": campaign, "since": since}


class MergeProposalUserUrlResolver:
    def __init__(self) -> None:
        self._forges: dict[str, Optional[Forge]] = {}

    def resolve(self, url, user):
        hostname = URL(url).host
        if hostname is None:
            return None
        if hostname not in self._forges:
            try:
                self._forges[hostname] = get_forge_by_hostname(hostname)
            except UnsupportedForge:
                self._forges[hostname] = None
        forge = self._forges[hostname]
        if forge is not None:
            return forge.get_user_url(user)
        else:
            return None


async def generate_ready_list(
    client,
    publisher_url: str,
    campaign: Optional[str],
    publish_status: Optional[str] = None,
):
    url = URL(publisher_url) / "publish-ready"
    params = {}
    if campaign is not None:
        params["campaign"] = campaign
    if publish_status is not None:
        params["publish_status"] = publish_status
    async with client.get(url, params=params, raise_for_status=True) as resp:
        data = await resp.json()
    return {"runs": data["runs"], "campaign": campaign}
