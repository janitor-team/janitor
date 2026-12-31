#!/usr/bin/python3

import asyncio
import logging
from collections.abc import AsyncIterable
from datetime import datetime, timedelta
from typing import Any, Optional

import aiohttp_jinja2
import asyncpg
import mimeparse
from aiohttp import ClientConnectorError, ClientResponseError, web
from breezy.revision import NULL_REVISION
from marshmallow import Schema, fields, validate
from yarl import URL

from janitor import splitout_env, state
from janitor.config import get_campaign_config
from janitor.site import (
    BuildDiffUnavailable,
    DebdiffRetrievalError,
    format_debdiff_error,
    forward_backend_status,
    get_archive_diff,
    stream_body,
    update_vars_from_request,
)
from janitor.vcs import VcsRequestFailed

PAGE_SIZE = 100


def page_links(
    url: URL, page: int, has_next: bool, last_page: Optional[int] = None
) -> dict[str, Any]:
    """Links to page ``page`` of a list and the pages around it.

    If the number of the last page is known, the first and last pages are
    listed too. A gap in the listed pages has ``None`` as number and URL.
    """

    def page_url(number: int) -> str:
        if number == 1:
            return str(url.without_query_params("page"))
        return str(url.update_query(page=number))

    if last_page is None:
        numbers = list(range(max(1, page - 4), (page + 1 if has_next else page) + 1))
    else:
        numbers = sorted(
            {1, last_page, *range(max(1, page - 4), min(last_page, page + 4) + 1)}
        )
    pages: list[dict[str, Any]] = []
    for number in numbers:
        if pages and number != pages[-1]["number"] + 1:
            pages.append({"number": None, "url": None})
        pages.append({"number": number, "url": page_url(number)})
    return {
        "page": page,
        "pages": pages,
        "previous_url": page_url(page - 1) if page > 1 else None,
        "next_url": page_url(page + 1) if has_next else None,
    }


MAX_PSQL_BIGINT = 2**63 - 1


class LimitQuerySchema(Schema):
    limit = fields.Int(
        load_default=100, validate=validate.Range(min=0, max=MAX_PSQL_BIGINT)
    )


async def get_previous_runs(client, runner_url: str, codebase: str, campaign: str):
    url = URL(runner_url) / "runs"
    async with client.get(
        url,
        params={"codebase": codebase, "campaign": campaign},
        raise_for_status=True,
    ) as resp:
        data = await resp.json()
    runs = []
    for entry in data["runs"]:
        entry = dict(entry)
        entry["start_time"] = datetime.fromisoformat(entry["start_time"])
        entry["finish_time"] = datetime.fromisoformat(entry["finish_time"])
        runs.append(entry)
    return runs


async def get_run_reviews(client, runner_url: str, run_id: str) -> list[dict[str, Any]]:
    """Fetch the reviews recorded for a run from the runner."""
    url = URL(runner_url) / "runs" / run_id / "reviews"
    async with client.get(url, raise_for_status=True) as resp:
        data = await resp.json()
    reviews = []
    for entry in data["reviews"]:
        entry = dict(entry)
        entry["reviewed_at"] = datetime.fromisoformat(entry["reviewed_at"])
        reviews.append(entry)
    return reviews


async def get_candidate(conn: asyncpg.Connection, codebase: str, campaign: str):
    return await conn.fetchrow(
        "SELECT context, value, success_chance FROM candidate "
        "WHERE codebase = $1 AND campaign = $2",
        codebase,
        campaign,
    )


async def iter_candidates(
    conn: asyncpg.Connection,
    codebases: Optional[list[str]] = None,
    campaign: Optional[str] = None,
):
    query = """
SELECT
  codebase AS codebase,
  campaign,
  context AS context,
  value AS value,
  success_chance AS success_chance
FROM candidate
"""
    args = []
    if campaign is not None and codebases is not None:
        query += " WHERE codebase = ANY($1::text[]) AND campaign = $2"
        args.extend([codebases, campaign])
    elif campaign is not None:
        query += " WHERE campaign = $1"
        args.append(campaign)
    elif codebases is not None:
        query += " WHERE codebase = ANY($1::text[])"
        args.append(codebases)
    return await conn.fetch(query, *args)


async def get_last_unabsorbed_run(
    conn: asyncpg.Connection, codebase: str, campaign: str
):
    args = []
    query = """
SELECT
  id,
  command,
  start_time,
  finish_time,
  description,
  debian_build.version AS build_version,
  debian_build.distribution AS build_distribution,
  debian_build.lintian_result AS lintian_result,
  debian_build.binary_packages AS binary_packages,
  result_code,
  main_branch_revision,
  revision,
  context,
  result,
  campaign,
  instigated_context,
  vcs_type,
  branch_url,
  logfilenames,
  last_unabsorbed_runs.worker AS worker_name,
  worker.link AS worker_link,
  array(SELECT row(role, remote_name, base_revision,
   revision) FROM new_result_branch WHERE run_id = id) AS result_branches,
  result_tags,
  change_set,
  failure_stage,
  failure_transient,
  codebase,
  publish_status
FROM
  last_unabsorbed_runs
LEFT JOIN worker ON worker.name = last_unabsorbed_runs.worker
LEFT JOIN debian_build ON last_unabsorbed_runs.id = debian_build.run_id
WHERE codebase = $1 AND campaign = $2
ORDER BY codebase, campaign DESC, start_time DESC
LIMIT 1
"""
    args = [codebase, campaign]
    return await conn.fetchrow(query, *args)


async def get_run(conn: asyncpg.Connection, run_id):
    query = """
SELECT
    id, command, start_time, finish_time, description, codebase,
    debian_build.version AS build_version,
    debian_build.distribution AS build_distribution,
    debian_build.lintian_result AS lintian_result,
    debian_build.binary_packages AS binary_packages,
    result_code,
    main_branch_revision, revision, context, result, campaign,
    instigated_context, vcs_type, branch_url, logfilenames,
    run.worker AS worker_name,
    worker.link AS worker_link,
    array(SELECT row(role, remote_name, base_revision,
     revision) FROM new_result_branch WHERE run_id = id) AS result_branches,
    result_tags,
    resume_from,
    change_set,
    failure_stage,
    failure_transient,
    codebase,
    publish_status
FROM
    run
LEFT JOIN worker ON worker.name = run.worker
LEFT JOIN
    debian_build ON debian_build.run_id = run.id
WHERE id = $1
"""
    return await conn.fetchrow(query, run_id)


def _shape_run_detail(data):
    """Reshape a runner RunDetailResponse body for template consumption.

    * `result_branches` are projected to 4-tuples
      `(role, remote_name, base_revision, revision)`.
    * `result_tags` are projected to `(actual_name, revision)` tuples.
    * The nested `debian_build` object is flattened into `build_version`,
      `build_distribution`, `lintian_result`, `binary_packages`.
    """
    run = dict(data)
    run["start_time"] = datetime.fromisoformat(run["start_time"])
    run["finish_time"] = datetime.fromisoformat(run["finish_time"])
    run["result_branches"] = [
        (b["role"], b["remote_name"], b["base_revision"], b["revision"])
        for b in run.get("result_branches") or []
    ]
    if run.get("result_tags") is not None:
        run["result_tags"] = [
            (t["actual_name"], t["revision"]) for t in run["result_tags"]
        ]
    debian = run.pop("debian_build", None) or {}
    run["build_version"] = debian.get("version")
    run["build_distribution"] = debian.get("distribution")
    run["lintian_result"] = debian.get("lintian_result")
    run["binary_packages"] = debian.get("binary_packages")
    return run


async def fetch_run_detail(client, runner_url: str, run_id: str):
    """Fetch a run's detail from the runner, shaped like `get_run`."""
    url = URL(runner_url) / "runs" / run_id
    async with client.get(url) as resp:
        await forward_backend_status(resp)
        resp.raise_for_status()
        data = await resp.json()
    return _shape_run_detail(data)


async def fetch_unchanged_run(
    client, runner_url: str, codebase: str, main_branch_revision: bytes
):
    """Fetch the latest control/unchanged run for (codebase, revision).

    Returns the same flattened shape as :func:`fetch_run_detail`, or None
    when no such run exists.
    """
    url = URL(runner_url) / "runs" / "unchanged"
    params = {"codebase": codebase, "revision": main_branch_revision.decode("utf-8")}
    async with client.get(url, params=params) as resp:
        if resp.status == 404:
            return None
        resp.raise_for_status()
        data = await resp.json()
    return _shape_run_detail(data)


async def _fetch_codebase_merge_proposals(
    client, publisher_url, codebase_name, campaign
):
    if not publisher_url:
        return []
    url = URL(publisher_url) / "c" / codebase_name / "merge-proposals"
    async with client.get(
        url, params={"campaign": campaign}, raise_for_status=True
    ) as resp:
        data = await resp.json()
    return [(entry["url"], entry.get("status")) for entry in data]


async def generate_codebase_context(
    db,
    config,
    campaign,
    client,
    differ_url,
    vcs_managers,
    codebase_name,
    span,
    run_id=None,
    publisher_url: Optional[str] = None,
    runner_url: Optional[str] = None,
):
    async with db.acquire() as conn:
        with span.new_child("sql:codebase"):
            codebase = await conn.fetchrow(
                """\
SELECT codebase.*, named_publish_policy.per_branch_policy AS publish_policy
FROM codebase
LEFT JOIN candidate ON codebase.name = candidate.codebase AND candidate.campaign = $2
LEFT JOIN named_publish_policy ON named_publish_policy.name = candidate.publish_policy
WHERE codebase.name = $1""",
                codebase_name,
                campaign,
            )
        if codebase is None:
            raise web.HTTPNotFound(text=f"no such codebase: {codebase_name}")
        if run_id is not None:
            if runner_url is None:
                raise web.HTTPInternalServerError(text="runner_url not configured")
            with span.new_child("runner:get-run"):
                run = await fetch_run_detail(client, runner_url, run_id)
            merge_proposals = []
        else:
            with span.new_child("sql:unchanged-run"):
                run = await get_last_unabsorbed_run(conn, codebase_name, campaign)
            with span.new_child("publisher:merge-proposals"):
                merge_proposals = await _fetch_codebase_merge_proposals(
                    client, publisher_url, codebase["name"], campaign
                )
        if run is None:
            # No runs recorded
            run_id = None
            unchanged_run = None
        else:
            run_id = run["id"]
            if run["main_branch_revision"]:
                if runner_url is None:
                    raise web.HTTPInternalServerError(text="runner_url not configured")
                with span.new_child("runner:unchanged-run"):
                    unchanged_run = await fetch_unchanged_run(
                        client,
                        runner_url,
                        run["codebase"],
                        run["main_branch_revision"].encode("utf-8"),
                    )
            else:
                unchanged_run = None

    if run_id:
        if runner_url is None:
            raise web.HTTPInternalServerError(text="runner_url not configured")
        with span.new_child("runner:reviews"):
            reviews = await get_run_reviews(client, runner_url, run_id)
    else:
        reviews = None

    async def fetch(name, query, *args):
        async with db.acquire() as conn:
            with span.new_child(name):
                return await query(conn, *args)

    async def queue_position():
        if runner_url is None:
            return (None, None)
        with span.new_child("queue-position"):
            try:
                async with client.get(
                    URL(runner_url) / "queue" / "position",
                    params={"codebase": codebase["name"], "campaign": campaign},
                    raise_for_status=True,
                ) as resp:
                    ret = await resp.json()
            except (ClientResponseError, ClientConnectorError) as e:
                logging.warning(
                    "Unable to retrieve queue position for %s/%s: %r",
                    codebase["name"],
                    campaign,
                    e,
                )
                return (None, None)
        if ret["wait_time"] is None:
            return (ret["position"], None)
        return (ret["position"], timedelta(seconds=ret["wait_time"]))

    async def previous_runs_via_runner():
        if runner_url is None:
            return []
        with span.new_child("runner:previous-runs"):
            return await get_previous_runs(
                client, runner_url, codebase["name"], campaign
            )

    candidate, previous_runs, (queue_position, queue_wait_time) = await asyncio.gather(
        fetch("sql:candidate", get_candidate, codebase["name"], campaign),
        previous_runs_via_runner(),
        queue_position(),
    )
    if candidate is not None:
        (candidate_context, candidate_value, candidate_success_chance) = candidate
    else:
        candidate_context = None
        candidate_value = None
        candidate_success_chance = None

    async def show_diff(role):
        try:
            (remote_name, base_revid, revid) = state.get_result_branch(
                run["result_branches"], role
            )
        except KeyError:
            return f"no result branch with role {role}"
        if base_revid == revid:
            return ""
        if run["vcs_type"] is None:
            return "not in a VCS"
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
                return diff.decode("utf-8", "replace")
        except VcsRequestFailed as e:
            return f"Unable to retrieve diff; error {e.status or e}"

    async def show_debdiff():
        if not run["build_version"]:
            return ""
        if not unchanged_run or not unchanged_run["build_version"]:
            return ""
        try:
            with span.new_child("archive-diff"):
                debdiff, content_type = await get_archive_diff(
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

    kwargs: dict[str, Any] = {}
    kwargs.update([(k, v) for (k, v) in codebase.items() if k != "name"])

    if run:
        kwargs.update(run)
        env, plain_command = splitout_env(run["command"])
        kwargs["env"] = env
        kwargs["plain_command"] = plain_command
    else:
        env = {}

    campaign_config = get_campaign_config(config, campaign)

    kwargs.update(
        {
            "codebase": codebase["name"],
            "reviews": reviews,
            "unchanged_run": unchanged_run,
            "merge_proposals": merge_proposals,
            "run_id": run_id,
            "campaign_name": campaign,
            "campaign": campaign_config,
            "show_diff": show_diff,
            "show_debdiff": show_debdiff,
            "previous_runs": previous_runs,
            "run": run,
            "candidate_context": candidate_context,
            "candidate_success_chance": candidate_success_chance,
            "candidate_value": candidate_value,
            "queue_position": queue_position,
            "queue_wait_time": queue_wait_time,
            "changelog_policy": env.get("DEB_UPDATE_CHANGELOG", "auto"),
            "config": config,
        }
    )
    return kwargs


async def generate_candidates(db, campaign):
    candidates = []
    async with db.acquire() as conn:
        for row in await iter_candidates(conn, campaign=campaign):
            candidates.append((row["codebase"], row["value"]))
        candidates.sort(
            key=lambda x: x[1] if x[1] is not None else float("-inf"), reverse=True
        )
    return {"candidates": candidates, "campaign": campaign}


def html_template(template_name, headers={}):  # noqa: B006
    def decorator(fn):
        async def handle(request):
            vs = await fn(request)
            if isinstance(vs, web.Response):
                return vs
            text = await render_template_for_request(template_name, request, vs)
            return web.Response(content_type="text/html", text=text, headers=headers)

        return handle

    return decorator


async def render_template_for_request(templatename, request, vs: dict[str, Any]):
    update_vars_from_request(vs, request)
    return await aiohttp_jinja2.render_string_async(templatename, request, vs)


# Logs bigger than this are always sent as plain text. Browsers take much
# longer and use much more memory to show a big log wrapped in a page than
# as plain text.
MAX_LOG_PAGE_SIZE = 2 * 1024 * 1024


def _prefers_html(request: web.Request) -> bool:
    best_match = mimeparse.best_match(
        ["text/html", "text/plain"], request.headers.get("Accept", "*/*")
    )
    if not best_match:
        raise web.HTTPNotAcceptable(
            text="Acceptable content types: text/html, text/plain"
        )
    return best_match == "text/html"


async def read_log_head(request: web.Request, chunks: AsyncIterable[bytes]) -> bytes:
    """Read the part of a run log that log_response needs before it can answer.

    That is all of the log if it is sent as a page.
    """
    limit = MAX_LOG_PAGE_SIZE if _prefers_html(request) else 0
    head = bytearray()
    async for chunk in chunks:
        head += chunk
        if len(head) > limit:
            break
    return bytes(head)


async def log_response(
    request: web.Request,
    head: bytes,
    chunks: AsyncIterable[bytes],
    run_id: str,
    filename: str,
    run_url: URL,
    *,
    content_length: Optional[int] = None,
) -> web.StreamResponse:
    """Send a run log as plain text, or as a page when the client prefers HTML.

    Logs bigger than MAX_LOG_PAGE_SIZE are always plain text.

    Args:
      head: Start of the log, from read_log_head
      chunks: Rest of the log
    """
    if _prefers_html(request) and len(head) <= MAX_LOG_PAGE_SIZE:
        text = await render_template_for_request(
            "log.html",
            request,
            {
                "log": head.decode("utf-8", "replace"),
                "run_id": run_id,
                "filename": filename,
                "run_url": run_url,
            },
        )
        return web.Response(
            text=text, content_type="text/html", headers={"Vary": "Accept"}
        )
    response = web.StreamResponse(headers={"Vary": "Accept"})
    response.content_type = "text/plain"
    response.charset = "utf-8"
    response.content_length = content_length
    await stream_body(request, response, chunks, head=head)
    return response
