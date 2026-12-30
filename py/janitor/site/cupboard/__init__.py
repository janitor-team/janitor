#!/usr/bin/python
# Copyright (C) 2019-2022 Jelmer Vernooij <jelmer@jelmer.uk>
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

"""Serve the Janitor cupboard site."""

import logging
import re
from collections.abc import Mapping
from datetime import date, datetime
from typing import Any, Optional

import aiohttp_jinja2
import asyncpg
from aiohttp import ClientSession, web
from aiohttp.web_middlewares import normalize_path_middleware
from jinja2 import select_autoescape
from marshmallow import Schema, fields, validate
from webargs.aiohttpparser import use_kwargs
from yarl import URL

from janitor import (
    CAMPAIGN_REGEX,
    CHANGE_SET_REGEX,
    CODEBASE_REGEX,
    FILENAME_REGEX,
    PUBLISH_ID_REGEX,
    RUN_ID_REGEX,
    tracing,
)
from janitor.artifacts import ArtifactsMissing
from janitor.logs import LogRetrievalError
from janitor.site import template_loader
from janitor.vcs import get_vcs_managers_from_config

from .. import (
    check_admin,
    check_logged_in,
    is_admin,
    is_qa_reviewer,
    worker_link_is_global,
)
from ..common import (
    PAGE_SIZE,
    LimitQuerySchema,
    html_template,
    log_response,
    page_links,
)
from ..pkg import MergeProposalUserUrlResolver
from ..setup import setup_postgres

routes = web.RouteTableDef()
# Only served if there is a publisher.
publisher_routes = web.RouteTableDef()


class PageQuerySchema(Schema):
    page = fields.Int(load_default=1, validate=validate.Range(min=1))


@routes.get("/cupboard/rejected", name="cupboard-rejected")
@html_template("cupboard/rejected.html", headers={"Vary": "Cookie"})
@use_kwargs(PageQuerySchema(), locations=("query",))
async def handle_rejected(request, page):
    from .review import generate_rejected

    campaign = request.query.get("campaign")
    async with request.app["pool"].acquire() as conn:
        return await generate_rejected(
            conn, request.app["config"], request.rel_url, page, campaign=campaign
        )


async def generate_history(conn, url: URL, page: int, page_size: int = PAGE_SIZE):
    query = """\
SELECT finish_time, codebase, campaign, worker.link AS worker_link,
worker as worker_name, finish_time - start_time AS duration,
result_code, id, description, failure_transient FROM run
LEFT JOIN worker ON worker.name = run.worker
ORDER BY finish_time DESC, id LIMIT $1 OFFSET $2"""
    runs = await conn.fetch(query, page_size, (page - 1) * page_size)
    total = await conn.fetchval("SELECT count(*) FROM run")
    last_page = max(1, -(-total // page_size))
    return {
        "count": page_size,
        "history": runs,
        **page_links(url, page, page < last_page, last_page=last_page),
    }


@routes.get("/cupboard/history", name="history")
@html_template("cupboard/history.html", headers={"Vary": "Cookie"})
@use_kwargs(PageQuerySchema(), locations=("query",))
async def handle_history(request, page):
    async with request.app["pool"].acquire() as conn:
        return await generate_history(conn, request.rel_url, page)


@routes.get("/cupboard/reprocess-logs", name="reprocess-logs")
@html_template("cupboard/reprocess-logs.html")
async def handle_reprocess_logs(request):
    check_admin(request)
    return {}


@routes.get("/cupboard/workers", name="workers")
@html_template("cupboard/workers.html", headers={"Vary": "Cookie"})
async def handle_workers(request):
    url = URL(request.app["runner_url"]) / "admin" / "workers"
    async with request.app["http_client_session"].get(
        url, raise_for_status=True
    ) as resp:
        data = await resp.json()
    workers = []
    for entry in data.get("workers", []):
        link = entry.get("link")
        workers.append(
            {
                "name": entry["name"],
                "link": link if worker_link_is_global(link) else None,
                "run_count": entry["run_count"],
            }
        )
    return {"workers": workers}


@routes.get("/cupboard/queue", name="queue")
@html_template("cupboard/queue.html", headers={"Vary": "Cookie"})
@use_kwargs(PageQuerySchema(), locations=("query",))
async def handle_queue(request, page):
    from .queue import write_queue

    ret = await write_queue(
        request.app["pool"],
        queue_status=request.app["runner_status"],
        limit=PAGE_SIZE + 1,
        offset=(page - 1) * PAGE_SIZE,
    )
    ret.update(page_links(request.rel_url, page, len(ret["queue"]) > PAGE_SIZE))
    ret["queue"] = ret["queue"][:PAGE_SIZE]
    return ret


async def generate_never_processed(
    conn, url: URL, page: int, campaign: Optional[str], page_size: int = PAGE_SIZE
):
    query = """\
select c.codebase, c.campaign from candidate c
where not exists (
    SELECT FROM run WHERE run.codebase = c.codebase AND c.campaign = run.campaign)
and ($1::text is null or c.campaign = $1)
order by c.codebase, c.campaign limit $2 offset $3"""
    rows = await conn.fetch(query, campaign, page_size + 1, (page - 1) * page_size)
    return {
        "never_processed": rows[:page_size],
        "campaign": campaign,
        **page_links(url, page, len(rows) > page_size),
    }


@routes.get("/cupboard/never-processed", name="never-processed")
@html_template("cupboard/never-processed.html", headers={"Vary": "Cookie"})
@use_kwargs(PageQuerySchema(), locations=("query",))
async def handle_never_processed(request, page):
    campaign = request.query.get("campaign")
    if campaign is not None and campaign.lower() == "_all":
        campaign = None
    async with request.app["pool"].acquire() as conn:
        return await generate_never_processed(
            conn, request.rel_url, page, campaign or None
        )


@routes.get("/cupboard/result-codes/", name="result-code-list")
@html_template("cupboard/result-code-index.html", headers={"Vary": "Cookie"})
async def handle_result_codes(request):
    campaign = request.query.get("campaign")
    exclude_never_processed = request.query.get("exclude_never_processed") == "on"
    include_transient = request.query.get("include_transient") == "on"
    include_historical = request.query.get("include_historical") == "on"
    if campaign is not None and campaign.lower() == "_all":
        campaign = None
    all_campaigns = [c.name for c in request.app["config"].campaign]
    args = [[campaign] if campaign else all_campaigns]
    async with request.app["pool"].acquire() as conn:
        if include_transient:
            query = """\
    select (
            case when result_code = 'nothing-new-to-do' then 'success'
            else result_code end), count(result_code) from last_runs AS run
    """
        else:
            query = """\
    select result_code, count(result_code) from last_effective_runs AS run
    """
        query += " where campaign = ANY($1::text[])"
        if not include_historical:
            query += (
                " AND EXISTS (SELECT FROM candidate WHERE "
                "run.codebase = candidate.codebase AND "
                "run.campaign = candidate.campaign AND "
                "(run.change_set = candidate.change_set OR candidate.change_set is NULL))"
            )
        query += " group by 1"
        if not exclude_never_processed:
            query = f"""({query}) union
    select 'never-processed', count(*) from candidate c
        where not exists (
            SELECT FROM run WHERE run.codebase = c.codebase AND c.campaign = run.campaign)
        and campaign = ANY($1::text[]) order by 2 desc
    """
        return {
            "exclude_never_processed": exclude_never_processed,
            "include_transient": include_transient,
            "include_historical": include_historical,
            "result_codes": await conn.fetch(query, *args),
            "campaign": campaign,
        }


@routes.get("/cupboard/failure-stages/", name="failure-stage-list")
@html_template("cupboard/failure-stage-index.html", headers={"Vary": "Cookie"})
async def handle_failure_stages(request):
    campaign = request.query.get("campaign")
    include_transient = request.query.get("include_transient") == "on"
    include_historical = request.query.get("include_historical") == "on"
    if campaign is not None and campaign.lower() == "_all":
        campaign = None
    all_campaigns = [c.name for c in request.app["config"].campaign]
    args = [[campaign] if campaign else all_campaigns]
    async with request.app["pool"].acquire() as conn:
        if include_transient:
            query = """\
    select failure_stage, count(failure_stage) from last_runs AS run
    """
        else:
            query = """\
    select failure_stage, count(failure_stage) from last_effective_runs AS run
    """
        query += " where campaign = ANY($1::text[])"
        if not include_historical:
            query += (
                " AND EXISTS (SELECT FROM candidate WHERE "
                "run.codebase = candidate.codebase AND "
                "run.campaign = candidate.campaign AND "
                "(run.change_set = candidate.change_set OR candidate.change_set is NULL))"
            )
        query += " group by 1 having count(failure_stage) > 0"
        return {
            "include_transient": include_transient,
            "include_historical": include_historical,
            "failure_stages": await conn.fetch(query, *args),
            "campaign": campaign,
        }


@routes.get("/cupboard/result-codes/{code:[a-z0-9][a-z0-9._-]*}", name="result-code")
@html_template("cupboard/result-code.html", headers={"Vary": "Cookie"})
async def handle_result_code(request):
    campaign = request.query.get("campaign")
    include_transient = request.query.get("include_transient") == "on"
    include_historical = request.query.get("include_historical") == "on"
    if campaign is not None and campaign.lower() == "_all":
        campaign = None
    code = request.match_info["code"]
    if code == "success":
        table = "last_runs"
        codes = ["success", "nothing-new-to-do"]
    else:
        codes = [code]
        if include_transient:
            table = "last_runs"
        else:
            table = "last_effective_runs"
    query = (
        f"SELECT * FROM {table} AS run "
        "WHERE result_code = ANY($1::text[]) AND campaign = ANY($2::text[])"
    )
    if not include_historical:
        query += (
            " AND EXISTS (SELECT FROM candidate WHERE "
            "run.codebase = candidate.codebase AND "
            "run.campaign = candidate.campaign AND "
            "(run.change_set = candidate.change_set OR candidate.change_set IS NULL))"
        )
    all_campaigns = [c.name for c in request.app["config"].campaign]
    async with request.app["pool"].acquire() as conn:
        return {
            "code": code,
            "runs": await conn.fetch(
                query, codes, [campaign] if campaign else all_campaigns
            ),
            "campaign": campaign,
            "include_historical": include_historical,
            "include_transient": include_transient,
        }


@publisher_routes.get(f"/cupboard/publish/{{id:{PUBLISH_ID_REGEX}}}", name="publish")
@html_template("cupboard/publish.html")
async def handle_publish(request):
    id = request.match_info["id"]
    from .publish import write_publish

    return await write_publish(
        request.app["http_client_session"],
        request.app["publisher_url"],
        id,
    )


@publisher_routes.get("/cupboard/publish/", name="publish-history")
@html_template("cupboard/publish-history.html", headers={"Vary": "Cookie"})
@use_kwargs(LimitQuerySchema(), locations=("query",))
async def handle_publish_history(request, limit):
    from .publish import write_history

    return await write_history(
        request.app["http_client_session"],
        request.app["publisher_url"],
        limit=limit,
    )


REVIEW_FORM_VERDICTS = {
    "Approve": "approved",
    "Reject": "rejected",
    "Reschedule": "reschedule",
    "Abstain": "abstained",
}


class ReviewFormSchema(Schema):
    verdict = fields.Str(validate=validate.OneOf(REVIEW_FORM_VERDICTS))
    review_comment = fields.Str()


def parse_review_form(post: Mapping[str, str]) -> tuple[str, Optional[str]]:
    """Return the verdict and comment from a submitted review form."""
    verdict = REVIEW_FORM_VERDICTS[post["verdict"]]
    # Browsers always submit the textarea, empty or not.
    return verdict, post.get("review_comment") or None


class ReviewPostSchema(ReviewFormSchema):
    required_only = fields.Bool(load_default=True)
    # An unchecked checkbox is not part of the form data.
    publishable_only = fields.Bool(load_default=False)


class ReviewQuerySchema(Schema):
    publishable_only = fields.Bool(load_default=True)
    required_only = fields.Bool(load_default=True)


@routes.post("/cupboard/review", name="cupboard-review-post")
@use_kwargs(LimitQuerySchema(), locations=("query",))
@use_kwargs(ReviewPostSchema(), locations=("form",))
async def handle_review_post(request, limit, required_only, publishable_only, **form):
    from ...review import store_review
    from .review import generate_review, reviewed_run

    check_logged_in(request)

    post = await request.post()
    reviewed = None
    async with request.app["pool"].acquire() as conn:
        if "verdict" in form:
            verdict, review_comment = parse_review_form(form)
            if not re.fullmatch(RUN_ID_REGEX, post["run_id"]):
                raise web.HTTPNotFound(text=f"no run {post['run_id']}")
            try:
                user = request["user"]["email"]
            except KeyError:
                user = request["user"]["name"]
            await store_review(
                conn,
                request.app["http_client_session"],
                request.app["runner_url"],
                post["run_id"],
                verdict=verdict,
                comment=review_comment,
                reviewer=user,
                is_qa_reviewer=is_qa_reviewer(request),
            )
            reviewed = await reviewed_run(conn, post["run_id"], verdict)
        text = await generate_review(
            conn,
            request,
            request.app["http_client_session"],
            request.app["differ_url"],
            request.app["vcs_managers"],
            campaigns=post.getall("campaign", None),
            publishable_only=publishable_only,
            required_only=required_only,
            limit=limit,
            reviewed=reviewed,
        )
        return web.Response(
            content_type="text/html",
            text=text,
            headers={"Cache-Control": "no-cache"},
        )


@routes.get("/cupboard/review", name="cupboard-review")
@use_kwargs(LimitQuerySchema(), locations=("query",))
@use_kwargs(ReviewQuerySchema(), locations=("query",))
async def handle_review(request, limit, publishable_only, required_only):
    from .review import generate_review

    campaigns = request.query.getall("campaign", None)
    async with request.app["pool"].acquire() as conn:
        text = await generate_review(
            conn,
            request,
            request.app["http_client_session"],
            request.app["differ_url"],
            request.app["vcs_managers"],
            campaigns=campaigns,
            publishable_only=publishable_only,
            required_only=required_only,
            limit=limit,
        )
    return web.Response(
        content_type="text/html", text=text, headers={"Cache-Control": "no-cache"}
    )


@routes.get(
    f"/cupboard/c/{{codebase:{CODEBASE_REGEX}}}/{{run_id:{RUN_ID_REGEX}}}/",
    name="cupboard-run",
)
@html_template("cupboard/run.html", headers={"Vary": "Cookie"})
async def handle_run(request):
    from ..common import get_run
    from ..pkg import generate_run_file

    span = tracing.request_span(request)
    run_id = request.match_info["run_id"]
    codebase = request.match_info.get("codebase")
    async with request.app["pool"].acquire() as conn:
        with span.new_child("sql:run"):
            run = await get_run(conn, run_id)
            if run is None:
                raise web.HTTPNotFound(text=f"No run with id {run_id!r}")
    if codebase is not None and codebase != run["codebase"]:
        if run is None:
            raise web.HTTPNotFound(text=f"No run with id {run_id!r}")
    return await generate_run_file(
        request.app["pool"],
        request.app["http_client_session"],
        request.app["config"],
        request.app["differ_url"],
        request.app["publisher_url"],
        request.app["logfile_manager"],
        run,
        request.app["vcs_managers"],
        is_admin=is_admin(request),
        span=span,
        runner_url=request.app["runner_url"],
    )


@publisher_routes.get("/cupboard/broken-merge-proposals", name="broken-mps")
@html_template("cupboard/broken-merge-proposals.html", headers={"Vary": "Cookie"})
async def handle_broken_mps(request):
    async with request.app["pool"].acquire() as conn:
        broken_mps = await conn.fetch(
            """\
SELECT
  current_run.url,
  last_run.campaign,
  last_run.codebase,
  last_run.id,
  last_run.result_code,
  last_run.finish_time,
  last_run.description
FROM
  (SELECT DISTINCT ON (merge_proposal.url)
     merge_proposal.url,
     run.campaign,
     run.codebase,
     run.finish_time,
     merge_proposal.revision AS current_revision
   FROM merge_proposal
   JOIN run ON merge_proposal.revision = run.revision
   WHERE merge_proposal.status = 'open'
  ) AS current_run
LEFT JOIN last_runs AS last_run
ON
  current_run.campaign = last_run.campaign
  AND current_run.codebase = last_run.codebase
WHERE
  last_run.result_code NOT IN ('success', 'nothing-to-do', 'nothing-new-to-do')
ORDER BY
  current_run.url,
  last_run.finish_time DESC;
"""
        )

    return {"broken_mps": broken_mps}


@routes.get("/cupboard/", name="cupboard-start")
@html_template("cupboard/start.html")
async def handle_cupboard_start(request):
    return {"extra_cupboard_links": _extra_cupboard_links}


@routes.get(f"/cupboard/cs/{{id:{CHANGE_SET_REGEX}}}/", name="cupboard-changeset")
@html_template("cupboard/changeset.html", headers={"Vary": "Cookie"})
async def handle_changeset(request):
    span = tracing.request_span(request)
    async with request.app["pool"].acquire() as conn:
        with span.new_child("sql:changeset"):
            cs = await conn.fetchrow(
                "SELECT * FROM change_set WHERE id = $1", request.match_info["id"]
            )
        with span.new_child("sql:runs"):
            runs = await conn.fetch(
                "SELECT * FROM run WHERE change_set = $1 ORDER BY finish_time DESC",
                request.match_info["id"],
            )
        with span.new_child("sql:todo"):
            todo = await conn.fetch(
                "SELECT * FROM change_set_todo WHERE change_set = $1",
                request.match_info["id"],
            )
    return {"changeset": cs, "runs": runs, "todo": todo}


@routes.get("/cupboard/cs/", name="cupboard-changeset-list")
@html_template("cupboard/changeset-list.html", headers={"Vary": "Cookie"})
async def handle_changeset_list(request):
    span = tracing.request_span(request)
    async with request.app["pool"].acquire() as conn:
        with span.new_child("sql:changesets"):
            cs = await conn.fetch(
                """\
select * from change_set where exists (
    select from candidate where change_set = change_set.id)
"""
            )
    return {"changesets": cs}


@routes.get(f"/cupboard/run/{{run_id:{RUN_ID_REGEX}}}/", name="cupboard-run-redirect")
async def handle_run_redirect(request):
    run_id = request.match_info["run_id"]

    async with request.app["pool"].acquire() as conn:
        codebase = await conn.fetchval("SELECT codebase FROM run WHERE id = $1", run_id)
        if codebase is None:
            raise web.HTTPNotFound(text=f"No such run: {run_id}")
        raise web.HTTPPermanentRedirect(
            location=request.app.router["cupboard-run"].url_for(
                codebase=codebase, run_id=run_id
            )
        )


async def generate_codebase(conn, codebase):
    row = await conn.fetchrow(
        "SELECT name, url, web_url, branch, subpath, vcs_type, vcs_last_revision, "
        "last_scanned, value, inactive FROM codebase WHERE name = $1",
        codebase,
    )
    if row is None:
        raise web.HTTPNotFound(text=f"No such codebase: {codebase}")
    candidates = await conn.fetch(
        "SELECT campaign, command, context, value, success_chance, "
        "publish_policy, per_branch_policy, rate_limit_bucket FROM candidate "
        "LEFT JOIN named_publish_policy ON named_publish_policy.name = publish_policy "
        "WHERE codebase = $1 ORDER BY campaign, id",
        codebase,
    )
    runs = await conn.fetch(
        "SELECT id, campaign, finish_time, result_code, failure_transient "
        "FROM run WHERE codebase = $1 ORDER BY finish_time DESC",
        codebase,
    )
    return {"codebase": row, "candidates": candidates, "runs": runs}


@routes.get("/cupboard/c/", name="cupboard-codebase-query-redirect")
async def handle_codebase_query_redirect(request):
    codebase = request.query.get("codebase")
    if not codebase:
        raise web.HTTPNotFound(text="no codebase specified")
    raise web.HTTPFound(
        request.app.router["cupboard-codebase"].url_for(codebase=codebase)
    )


@routes.get(f"/cupboard/c/{{codebase:{CODEBASE_REGEX}}}/", name="cupboard-codebase")
@html_template("cupboard/codebase.html", headers={"Vary": "Cookie"})
async def handle_codebase(request):
    async with request.app["pool"].acquire() as conn:
        return await generate_codebase(conn, request.match_info["codebase"])


@routes.get("/cupboard/campaign/", name="cupboard-campaign-list")
@html_template("cupboard/campaign-list.html", headers={"Vary": "Cookie"})
async def handle_campaign_list(request):
    return {"campaigns": request.app["config"].campaign}


@routes.get(
    f"/cupboard/campaign/{{campaign:{CAMPAIGN_REGEX}}}/", name="cupboard-campaign"
)
@html_template("cupboard/campaign.html", headers={"Vary": "Cookie"})
async def handle_campaign(request):
    name = request.match_info["campaign"]
    try:
        campaign = request.app["config"].find_campaign(name)
    except KeyError as e:
        raise web.HTTPNotFound(text=f"No such campaign: {name}") from e
    return {"campaign": campaign}


@publisher_routes.get("/cupboard/merge-proposals", name="cupboard-merge-proposals")
@html_template("cupboard/merge-proposals.html", headers={"Vary": "Cookie"})
async def handle_merge_proposals(request):
    from .merge_proposals import write_merge_proposals

    campaign = request.match_info.get("campaign")
    return await write_merge_proposals(
        request.app["http_client_session"],
        request.app["publisher_url"],
        campaign,
    )


@publisher_routes.get("/cupboard/merge-proposal", name="cupboard-merge-proposal")
@html_template("cupboard/merge-proposal.html", headers={"Vary": "Cookie"})
async def handle_merge_proposal(request):
    from .merge_proposals import write_merge_proposal

    try:
        url = request.query["url"]
    except KeyError as e:
        raise web.HTTPBadRequest(text="no url specified") from e
    ret = await write_merge_proposal(
        request.app["http_client_session"],
        request.app["publisher_url"],
        url,
    )
    if ret["proposal"] is None:
        raise web.HTTPNotFound(text=f"No merge proposal {url}")
    return ret


@routes.get(
    f"/cupboard/c/{{codebase:{CODEBASE_REGEX}}}/{{run_id:{RUN_ID_REGEX}}}/{{filename:{FILENAME_REGEX}}}",
    name="cupboard-result-file",
)
async def handle_result_file(request):
    codebase = request.match_info["codebase"]
    filename = request.match_info["filename"]
    run_id = request.match_info["run_id"]
    if not re.match("^[a-z0-9-]+$", run_id) or len(run_id) < 5:
        raise web.HTTPNotFound(text=f"Invalid run run id {run_id}")
    if filename.endswith(".log") or re.match(r".*\.log\.[0-9]+", filename):
        if not re.match("^[+a-z0-9\\.]+$", filename) or len(filename) < 3:
            raise web.HTTPNotFound(text=f"No log file {filename} for run {run_id}")

        try:
            logfile = await request.app["logfile_manager"].get_log(
                codebase, run_id, filename
            )
            log = await logfile.read()
        except FileNotFoundError as e:
            raise web.HTTPNotFound(
                text=f"No log file {filename} for run {run_id}"
            ) from e
        except (PermissionError, LogRetrievalError) as e:
            logging.warning("Unable to read log %s for run %s: %s", filename, run_id, e)
            raise web.HTTPBadGateway(
                text=f"Unable to read log file {filename} for run {run_id}"
            ) from e
        run_url = request.app.router["cupboard-run"].url_for(
            codebase=codebase, run_id=run_id
        )
        return await log_response(request, log, run_id, filename, run_url)
    else:
        try:
            f = await request.app["artifact_manager"].get_artifact(run_id, filename)
        except ArtifactsMissing as e:
            raise web.HTTPNotFound(
                text=f"No artifact {filename} for run {run_id}"
            ) from e
        return web.Response(body=f)


@publisher_routes.get("/cupboard/ready", name="cupboard-ready")
@html_template("cupboard/ready-list.html", headers={"Vary": "Cookie"})
async def handle_ready_proposals(request):
    from ..pkg import generate_ready_list

    publish_status = request.query.get("publish_status")
    return await generate_ready_list(
        request.app["http_client_session"],
        request.app["publisher_url"],
        None,
        publish_status,
    )


@publisher_routes.get("/cupboard/done", name="cupboard-done")
@html_template("cupboard/done-list.html", headers={"Vary": "Cookie"})
async def handle_done_proposals(request):
    since_str = request.query.get("since")
    if since_str:
        try:
            since = datetime.fromisoformat(since_str)
        except ValueError as e:
            raise web.HTTPBadRequest(text="invalid since") from e
    else:
        # Default to beginning of the month
        since = datetime.fromisoformat(
            f"{date.today().year:04d}-{date.today().month:02d}-01"
        )

    async with request.app["pool"].acquire() as conn:
        oldest = await conn.fetchval("SELECT MIN(absorbed_at) FROM absorbed_runs")

        if since:
            orig_runs = await conn.fetch(
                "SELECT * FROM absorbed_runs WHERE absorbed_at >= $1 "
                "ORDER BY absorbed_at DESC NULLS LAST",
                since,
            )
        else:
            orig_runs = await conn.fetch(
                "SELECT * FROM absorbed_runs ORDER BY absorbed_at DESC NULLS LAST"
            )

    mp_user_url_resolver = MergeProposalUserUrlResolver()

    runs = []
    for orig_run in orig_runs:
        run = dict(orig_run)
        if not run["merged_by"]:
            run["merged_by_url"] = None
        else:
            run["merged_by_url"] = mp_user_url_resolver.resolve(
                run["merge_proposal_url"], run["merged_by"]
            )
        runs.append(run)

    return {"oldest": oldest, "runs": runs, "since": since}


_extra_cupboard_links: list[tuple[str, str]] = []


def register_cupboard_link(title: str, shortlink: str) -> None:
    _extra_cupboard_links.append((title, shortlink))


@routes.get(
    f"/cupboard/evaluate/{{run_id:{RUN_ID_REGEX}}}", name="cupboard-default-evaluate"
)
@html_template("cupboard/default-evaluate.html")
async def handle_cupboard_evaluate(request):
    run_id = request.match_info["run_id"]
    span = tracing.request_span(request)

    from .review import generate_evaluate

    return await generate_evaluate(
        request.app["pool"],
        request.app["vcs_managers"],
        request.app["http_client_session"],
        request.app["differ_url"],
        run_id,
        span,
    )


def register_cupboard_endpoints(
    app,
    *,
    config,
    publisher_url,
    runner_url,
    db=None,
    evaluate_url=None,
    git_url: Optional[str] = None,
):
    app.router.add_routes(routes)
    if publisher_url:
        app.router.add_routes(publisher_routes)
    from .api import create_app

    app.add_subapp(
        "/cupboard/api",
        create_app(
            config=config,
            publisher_url=publisher_url,
            runner_url=runner_url,
            db=db,
            git_url=git_url,
        ),
    )
    if evaluate_url is None:
        evaluate_url = app.router["cupboard-default-evaluate"].url_for(run_id="RUN_ID")
    app["evaluate_url"] = evaluate_url
    app["runner_status"] = None


def _review_scope_conditions(
    args: list[Any], campaigns: Optional[list[str]], publishable_only: bool
) -> list[str]:
    """Return the conditions for the unpublished runs a review page covers."""
    conditions = []
    if campaigns is not None:
        args.append(campaigns)
        conditions.append(f"campaign = ANY(${len(args)}::text[])")
    if publishable_only:
        conditions.append(
            "exists (select from unnest(unpublished_branches) where "
            "mode in ('propose', 'attempt-push', 'push-derived', 'push'))"
        )
    return conditions


def _awaiting_review_conditions(
    args: list[Any], required_only: Optional[bool], reviewer: Optional[str]
) -> list[str]:
    """Return the conditions for the runs the reviewer still has to review."""
    conditions = []
    if required_only:
        conditions.append("publish_status = 'needs-manual-review'")
    if reviewer is not None:
        args.append(reviewer)
        conditions.append(
            f"not exists (select from review where reviewer = ${len(args)} and run_id = id)"
        )
    return conditions


async def get_review_progress(
    conn: asyncpg.Connection,
    campaigns: Optional[list[str]] = None,
    publishable_only: bool = False,
    required_only: Optional[bool] = None,
    reviewer: Optional[str] = None,
) -> tuple[int, int]:
    """Return how many unpublished runs are reviewed, and how many there are.

    The runs that are not reviewed are those iter_needs_review() returns for the
    same arguments. With required_only, runs that never needed a review are not
    counted at all.
    """
    args: list[Any] = []
    scope = _review_scope_conditions(args, campaigns, publishable_only)
    if required_only:
        scope.append(
            "(publish_status = 'needs-manual-review' OR "
            "exists (select from review where run_id = id))"
        )
    awaiting = _awaiting_review_conditions(args, required_only, reviewer)
    row = await conn.fetchrow(
        "SELECT count(*) AS total, "
        f"count(*) FILTER (WHERE {' AND '.join(awaiting) or 'true'}) AS awaiting "
        f"FROM publish_ready WHERE {' AND '.join(scope) or 'true'}",
        *args,
    )
    return row["total"] - row["awaiting"], row["total"]


async def iter_needs_review(
    conn: asyncpg.Connection,
    campaigns: Optional[list[str]] = None,
    limit: Optional[int] = None,
    publishable_only: bool = False,
    required_only: Optional[bool] = None,
    reviewer: Optional[str] = None,
):
    args: list[Any] = []
    query = "SELECT id, codebase, campaign FROM publish_ready"
    conditions = _review_scope_conditions(args, campaigns, publishable_only)
    conditions.extend(_awaiting_review_conditions(args, required_only, reviewer))

    order_by = [
        "(SELECT COUNT(*) FROM review WHERE run_id = id) ASC",
        "exists (select from unnest(unpublished_branches) where "
        "mode in ('propose', 'attempt-push', 'push')) DESC",
    ]

    if conditions:
        query += " WHERE " + " AND ".join(conditions)

    order_by.extend(["value DESC NULLS LAST", "finish_time DESC"])

    if order_by:
        query += " ORDER BY " + ", ".join(order_by) + " "

    if limit is not None:
        query += f" LIMIT {limit}"
    return await conn.fetch(query, *args)


def create_app(
    *,
    config,
    publisher_url,
    runner_url,
    differ_url,
    evaluate_url=None,
    git_url: Optional[str] = None,
    db=None,
):
    trailing_slash_redirect = normalize_path_middleware(append_slash=True)
    app = web.Application(middlewares=[trailing_slash_redirect])
    if db is None:
        setup_postgres(app)
    else:
        app["pool"] = db

    async def persistent_session(app):
        app["http_client_session"] = session = ClientSession()
        yield
        await session.close()

    app.cleanup_ctx.append(persistent_session)

    app["vcs_managers"] = get_vcs_managers_from_config(config)
    app["differ_url"] = differ_url
    app["runner_url"] = runner_url
    app["publisher_url"] = publisher_url
    app["git_url"] = git_url

    app["config"] = config

    register_cupboard_endpoints(
        app,
        config=config,
        publisher_url=publisher_url,
        runner_url=runner_url,
        db=db,
        evaluate_url=evaluate_url,
        git_url=git_url,
    )

    aiohttp_jinja2.setup(
        app,
        loader=template_loader,
        enable_async=True,
        autoescape=select_autoescape(["html", "xml"]),
    )

    return app
