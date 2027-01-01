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

import asyncio
import json
import logging
import secrets
from datetime import timedelta
from typing import Any, Optional

import asyncpg
import mimeparse
from aiohttp import (
    ClientConnectorError,
    ClientResponseError,
    ClientSession,
    ContentTypeError,
    ServerDisconnectedError,
    web,
)
from aiohttp_apispec import (
    docs,
    form_schema,
    querystring_schema,
    response_schema,
    setup_aiohttp_apispec,
)
from aiojobs.aiohttp import setup as setup_aiojobs
from aiojobs.aiohttp import spawn
from marshmallow import Schema, ValidationError, fields, validate
from webargs.aiohttpparser import use_kwargs
from yarl import URL

from janitor import CAMPAIGN_REGEX, utcnow, version_string

from ... import tracing
from .. import (
    CHUNK_SIZE,
    check_admin,
    check_logged_in,
    hide_private_worker_links,
    is_qa_reviewer,
    stream_body,
    worker_link_is_global,
)
from ..api import (
    ScheduleRequestSchema,
    ScheduleResultSchema,
    load_schedule_form,
    post_schedule,
    request_backend,
    schedule_answer,
)
from ..api_tokens import api_token_middleware
from ..common import MAX_PSQL_BIGINT, render_template_for_request

routes = web.RouteTableDef()
# Only served if there is a publisher.
publisher_routes = web.RouteTableDef()


class MassRescheduleSchema(Schema):
    result_code = fields.Str(
        required=True,
        metadata={"description": "result code to match, or 'never-processed'"},
    )
    include_transient = fields.Str(metadata={"description": "'on' to include"})
    campaign = fields.Str()
    description_re = fields.Str(metadata={"description": "regex for description"})
    min_age = fields.Int(metadata={"description": "minimum age in days"})
    rejected = fields.Raw(metadata={"description": "if present, only rejected runs"})
    offset = fields.Int(metadata={"description": "offset from top of queue"})
    refresh = fields.Raw(metadata={"description": "if present, start from scratch"})


class CodebaseCampaignSchema(Schema):
    codebase = fields.Str()
    campaign = fields.Str()


@docs(summary="Reschedule all runs matching a set of criteria")
@form_schema(MassRescheduleSchema())
@response_schema(CodebaseCampaignSchema(many=True))
@routes.post("/mass-reschedule", name="admin-reschedule")
@use_kwargs(MassRescheduleSchema(), locations=("form",))
async def handle_mass_reschedule(
    request,
    result_code,
    include_transient="off",
    campaign=None,
    description_re=None,
    min_age=0,
    rejected=None,
    offset=0,
    refresh=None,
):
    check_admin(request)
    include_transient = include_transient == "on"
    rejected = rejected is not None
    refresh = refresh is not None
    config = request.app["config"]
    all_campaigns = [c.name for c in config.campaign]
    if result_code == "never-processed":
        query = "select c.codebase AS codebase, c.campaign from candidate c WHERE "
        params = []
        where = [
            "not exists (SELECT FROM run WHERE run.codebase = c.codebase AND c.campaign = run.campaign)"
        ]
        if campaign:
            params.append(campaign)
            where.append(f"c.campaign = ${len(params)}")
        else:
            params.append(all_campaigns)
            where.append(f"c.campaign = ANY(${len(params)}::text[])")
    else:
        if include_transient:
            table = "last_runs"
        else:
            table = "last_effective_runs"
        query = f"""
SELECT
codebase,
campaign,
finish_time - start_time as duration
FROM {table} AS run
WHERE
EXISTS (SELECT FROM candidate WHERE
run.codebase = candidate.codebase AND
run.campaign = candidate.campaign AND
(run.change_set = candidate.change_set OR candidate.change_set IS NULL))
AND """
        where = []
        params = []
        if result_code is not None:
            params.append(result_code)
            where.append(f"result_code = ${len(params)}")
        if campaign:
            params.append(campaign)
            where.append(f"campaign = ${len(params)}")
        else:
            params.append(all_campaigns)
            where.append(f"campaign = ANY(${len(params)}::text[])")
        if rejected:
            where.append("publish_status = 'rejected'")
        if description_re:
            params.append(description_re)
            where.append(f"description ~ ${len(params)}")
        if min_age:
            try:
                params.append(utcnow() - timedelta(days=min_age))
            except OverflowError as e:
                raise web.HTTPBadRequest(text=f"Invalid min_age: {min_age}") from e
            where.append(f"finish_time < ${len(params)}")
    query += " AND ".join(where)

    async with request.config_dict["pool"].acquire() as conn:
        try:
            runs = await conn.fetch(query, *params)
        except asyncpg.InvalidRegularExpressionError as e:
            raise web.HTTPBadRequest(text=f"Invalid regex: {e.message}") from e

    session = request.app["http_client_session"]

    async def do_reschedule():
        schedule_url = URL(request.app["runner_url"]) / "schedule"
        for run in runs:
            logging.info("Rescheduling %s, %s", run["codebase"], run["campaign"])
            try:
                async with session.post(
                    schedule_url,
                    json={
                        "codebase": run["codebase"],
                        "campaign": run["campaign"],
                        "requester": "reschedule",
                        "refresh": refresh,
                        "offset": offset,
                        "bucket": "reschedule",
                        "estimated_duration": (
                            run["duration"].total_seconds()
                            if run.get("duration")
                            else None
                        ),
                    },
                    raise_for_status=True,
                ):
                    pass
            except ClientResponseError as e:
                if e.status == 400:
                    logging.debug(
                        "Not rescheduling %s/%s: candidate unavailable",
                        run["codebase"],
                        run["campaign"],
                    )
                else:
                    logging.exception(
                        "Unable to reschedule %s/%s: %d: %s",
                        run["codebase"],
                        run["campaign"],
                        e.status,
                        e.message,
                    )

    await spawn(request, do_reschedule())
    best_match = mimeparse.best_match(
        ["text/html", "application/json"], request.headers.get("Accept", "*/*")
    )
    # A form posted without scripts goes back to its page.
    if best_match == "text/html" and "Referer" in request.headers:
        raise web.HTTPSeeOther(request.headers["Referer"])
    return web.json_response(
        [{"codebase": run["codebase"], "campaign": run["campaign"]} for run in runs]
    )


class NeedsReviewQuerySchema(Schema):
    reviewer = fields.Str(metadata={"description": "defaults to the current user"})
    publishable_only = fields.Str(load_default="true")
    required_only = fields.Str()
    limit = fields.Int(
        load_default=200, validate=validate.Range(min=0, max=MAX_PSQL_BIGINT)
    )


class NeedsReviewSchema(Schema):
    id = fields.Str(metadata={"description": "run identifier"})
    codebase = fields.Str()
    campaign = fields.Str()


@docs(summary="List runs that need review")
@querystring_schema(NeedsReviewQuerySchema())
@response_schema(NeedsReviewSchema(many=True))
@routes.get("/needs-review", name="needs-review")
@use_kwargs(NeedsReviewQuerySchema(only=["limit"]), locations=("query",))
async def handle_needs_review(request, limit):
    from . import iter_needs_review

    requested_campaign = request.match_info.get("campaign")
    reviewer = request.query.get("reviewer")
    if reviewer is None and request.get("user"):
        reviewer = request["user"].get("email")
    span = tracing.request_span(request)
    publishable_only = request.query.get("publishable_only", "true") == "true"
    if "required_only" in request.query:
        required_only = request.query["required_only"] == "true"
    else:
        required_only = None
    ret = []
    async with request.config_dict["pool"].acquire() as conn:
        with span.new_child("sql:needs-review"):
            for run_id, codebase, campaign in await iter_needs_review(
                conn,
                campaigns=([requested_campaign] if requested_campaign else None),
                required_only=required_only,
                publishable_only=publishable_only,
                reviewer=reviewer,
                limit=limit,
            ):
                ret.append({"codebase": codebase, "id": run_id, "campaign": campaign})
    return web.json_response(ret, status=200)


# TODO(jelmer): Drop this separate handler once
# https://github.com/maximdanilchenko/aiohttp-apispec/issues/139 is fixed;
# a handler shared between routes gets the other route's path parameters.
@docs(summary="List runs of a campaign that need review")
@querystring_schema(NeedsReviewQuerySchema())
@response_schema(NeedsReviewSchema(many=True))
@routes.get(
    "/{campaign:" + CAMPAIGN_REGEX + "}/needs-review", name="needs-review-campaign"
)
async def handle_campaign_needs_review(request):
    return await handle_needs_review(request)


class ReprocessOptionsSchema(Schema):
    dry_run = fields.Raw(metadata={"description": "if present, do not store results"})
    reschedule = fields.Raw(metadata={"description": "if present, reschedule"})


class ReprocessResultSchema(Schema):
    changed = fields.Bool()
    result_code = fields.Str()
    description = fields.Str(allow_none=True)
    failure_details = fields.Raw(allow_none=True)


@docs(summary="Reprocess the logs of a run")
@form_schema(ReprocessOptionsSchema())
@response_schema(ReprocessResultSchema())
@routes.post("/run/{run_id}/reprocess-logs", name="admin-reprocess-logs-run")
async def handle_run_reprocess_logs(request):
    post = await request.post()
    run_id = request.match_info["run_id"]
    url = URL(request.app["runner_url"]) / "runs" / run_id / "reprocess-logs"
    return await request_backend(
        request,
        "POST",
        url,
        "runner",
        json={"dry_run": "dry_run" in post, "reschedule": "reschedule" in post},
    )


@docs(
    summary="Get the merge proposal description of a run",
    responses={"200": {"description": "publisher response"}},
)
@publisher_routes.get(
    "/run/{run_id}/proposal-description", name="run-proposal-description"
)
async def handle_run_proposal_description(request):
    run_id = request.match_info["run_id"]
    url = URL(request.app["publisher_url"]) / "runs" / run_id / "proposal-description"
    return await request_backend(request, "GET", url, "publisher", params=request.query)


class ReprocessLogsSchema(ReprocessOptionsSchema):
    run_id = fields.List(fields.Str())
    campaign = fields.Str()
    description_re = fields.Str(metadata={"description": "regex for description"})
    min_age = fields.Int(metadata={"description": "minimum age in days"})


class ReprocessingSchema(Schema):
    codebase = fields.Str()
    campaign = fields.Str()
    log_id = fields.Str()


@docs(summary="Reprocess the logs of a set of runs")
@form_schema(ReprocessLogsSchema())
@response_schema(ReprocessingSchema(many=True))
@routes.post("/reprocess-logs", name="admin-reprocess-logs")
async def handle_reprocess_logs(request):
    check_admin(request)
    post = await request.post()
    body: dict[str, Any] = {
        "dry_run": "dry_run" in post,
        "reschedule": "reschedule" in post,
    }
    run_ids = post.getall("run_id", [])
    if run_ids:
        body["run_ids"] = run_ids
    else:
        if "campaign" in post:
            body["campaign"] = post["campaign"]
        if "description_re" in post:
            body["description_re"] = post["description_re"]
        if "min_age" in post:
            try:
                body["min_age"] = int(post["min_age"])
            except ValueError as e:
                raise web.HTTPBadRequest(text="min_age must be an integer") from e
    url = URL(request.app["runner_url"]) / "admin" / "runs" / "reprocess-logs"
    return await request_backend(request, "POST", url, "runner", json=body)


@docs(
    summary="Trigger an autopublish run in the publisher",
    responses={"200": {"description": "publisher response"}},
)
@publisher_routes.post("/publish/autopublish", name="publish-autopublish")
async def handle_publish_autopublish(request):
    check_admin(request)
    publisher_url = request.app["publisher_url"]
    url = URL(publisher_url) / "autopublish"
    try:
        async with request.app["http_client_session"].post(url) as resp:
            return web.Response(body=await resp.read(), status=resp.status)
    except ClientConnectorError:
        return web.Response(text="unable to contact publisher", status=400)


@docs(
    summary="Trigger a merge proposal scan in the publisher",
    responses={"200": {"description": "publisher response"}},
)
@publisher_routes.post("/publish/scan", name="publish-scan")
async def handle_publish_scan(request):
    check_admin(request)
    publisher_url = request.app["publisher_url"]
    url = URL(publisher_url) / "scan"
    try:
        async with request.app["http_client_session"].post(url) as resp:
            return web.Response(body=await resp.read(), status=resp.status)
    except ClientConnectorError:
        return web.Response(text="unable to contact publisher", status=400)


class WorkerSchema(Schema):
    name = fields.Str()
    link = fields.Url(
        allow_none=True, metadata={"description": "only set for global links"}
    )
    run_count = fields.Int()


@docs(summary="List workers")
@response_schema(WorkerSchema(many=True))
@routes.get("/workers", name="admin-workers-list")
async def handle_workers_list(request):
    check_admin(request)
    url = URL(request.app["runner_url"]) / "admin" / "workers"
    async with request.app["http_client_session"].get(
        url, raise_for_status=True
    ) as resp:
        data = await resp.json()
    workers = []
    for entry in sorted(data.get("workers", []), key=lambda e: e["name"]):
        link = entry.get("link")
        workers.append(
            {
                "name": entry["name"],
                "link": link if worker_link_is_global(link) else None,
                "run_count": entry["run_count"],
            }
        )
    return web.json_response(workers)


class WorkerAddSchema(Schema):
    name = fields.Str(required=True)
    link = fields.Url()


class WorkerCredentialsSchema(Schema):
    name = fields.Str()
    link = fields.Url(allow_none=True)
    password = fields.Str(metadata={"description": "generated password"})


@docs(summary="Add a worker")
@form_schema(WorkerAddSchema())
@response_schema(WorkerCredentialsSchema(), 201)
@routes.post("/workers", name="admin-workers-add")
async def handle_workers_add(request):
    check_admin(request)
    post = await request.post()
    try:
        name = post["name"]
    except KeyError as e:
        raise web.HTTPBadRequest(text="name not specified") from e
    link = post.get("link") or None
    password = secrets.token_urlsafe(24)
    async with request.config_dict["pool"].acquire() as conn:
        try:
            await conn.execute(
                "INSERT INTO worker (name, password, link) "
                "VALUES ($1, crypt($2, gen_salt('bf')), $3)",
                name,
                password,
                link,
            )
        except asyncpg.UniqueViolationError as e:
            raise web.HTTPConflict(text=f"worker {name!r} already exists") from e
    return web.json_response(
        {"name": name, "link": link, "password": password}, status=201
    )


class WorkerNameSchema(Schema):
    name = fields.Str()


@docs(summary="Remove a worker")
@response_schema(WorkerNameSchema())
@routes.delete("/workers/{name}", name="admin-workers-delete")
async def handle_workers_delete(request):
    check_admin(request)
    name = request.match_info["name"]
    async with request.config_dict["pool"].acquire() as conn:
        try:
            result = await conn.execute("DELETE FROM worker WHERE name = $1", name)
        except asyncpg.ForeignKeyViolationError as e:
            raise web.HTTPConflict(text=f"worker {name!r} has runs") from e
    # asyncpg returns e.g. "DELETE 1" or "DELETE 0"
    if result.endswith(" 0"):
        raise web.HTTPNotFound(text=f"no such worker {name!r}")
    return web.json_response({"name": name})


class ReasonSchema(Schema):
    reason = fields.Str()


class ErrorSchema(Schema):
    error = fields.Str()


@docs(summary="Reschedule a run")
@form_schema(ScheduleRequestSchema())
@response_schema(ScheduleResultSchema())
@routes.post("/run/{run_id}/reschedule", name="run-reschedule")
async def handle_run_reschedule(request):
    check_logged_in(request)
    run_id = request.match_info["run_id"]
    page = str(URL("/cupboard/run") / run_id / "")
    try:
        form = await load_schedule_form(request)
    except ValidationError as e:
        resp = web.json_response(e.messages, status=400)
    else:
        data = {"run_id": run_id, "bucket": "manual", **form}
        resp = await post_schedule(request, data)
    return await schedule_answer(request, resp, "new run", page)


@docs(summary="Schedule a control run for a run")
@form_schema(ScheduleRequestSchema())
@response_schema(ScheduleResultSchema())
@routes.post("/run/{run_id}/schedule-control", name="run-schedule-control")
async def handle_schedule_control(request):
    check_logged_in(request)
    run_id = request.match_info["run_id"]
    page = str(URL("/cupboard/run") / run_id / "")
    try:
        form = await load_schedule_form(request)
    except ValidationError as e:
        resp = web.json_response(e.messages, status=400)
    else:
        resp = await _schedule_control(request, {"run_id": run_id, **form})
    return await schedule_answer(request, resp, "control run", page)


async def _schedule_control(request, data):
    schedule_url = URL(request.app["runner_url"]) / "schedule-control"
    queue_position_url = URL(request.app["runner_url"]) / "queue" / "position"
    resp = await request_backend(request, "POST", schedule_url, "runner", json=data)
    if resp.status >= 400:
        return resp
    ret = json.loads(resp.body)
    resp = await request_backend(
        request,
        "GET",
        queue_position_url,
        "runner",
        params={"campaign": ret["campaign"], "codebase": ret["codebase"]},
    )
    if resp.status >= 400:
        return resp
    queue_position = json.loads(resp.body)
    ret["queue_position"] = queue_position["position"]
    ret["queue_wait_time"] = queue_position["wait_time"]
    return web.json_response(ret)


class MergeProposalChangeSchema(Schema):
    url = fields.Url(required=True, metadata={"description": "merge proposal URL"})
    status = fields.Str(required=True, metadata={"description": "new status"})


@docs(
    summary="Change the status of a merge proposal",
    responses={"200": {"description": "status changed"}},
)
@form_schema(MergeProposalChangeSchema())
@routes.post("/merge-proposal", name="merge-proposal")
async def handle_merge_proposal_change(request):
    check_admin(request)
    post = await request.post()
    try:
        data = {"url": post["url"], "status": post["status"]}
    except KeyError as e:
        raise web.HTTPBadRequest(text=f"No {e.args[0]} specified") from e

    url = URL(request.app["publisher_url"]) / "merge-proposal"
    return await request_backend(
        request,
        "POST",
        url,
        "publisher",
        data=data,
    )


class RefreshProposalStatusSchema(Schema):
    url = fields.Url(required=True, metadata={"description": "merge proposal URL"})


@docs(
    summary="Refresh the status of a merge proposal",
    produces=["text/plain"],
    responses={"202": {"description": "refresh scheduled"}},
)
@form_schema(RefreshProposalStatusSchema())
@routes.post("/refresh-proposal-status", name="refresh-proposal-status")
async def handle_refresh_proposal_status(request):
    check_logged_in(request)
    post = await request.post()
    try:
        mp_url = post["url"]
    except KeyError as e:
        raise web.HTTPBadRequest(text="No URL specified") from e

    data = {"url": mp_url}
    url = URL(request.app["publisher_url"]) / "refresh-status"
    async with request.app["http_client_session"].post(url, data=data) as resp:
        if resp.status in (200, 202):
            return web.Response(text="Success", status=resp.status)
        return web.Response(text=(await resp.text()), status=resp.status)


class QueueItemSchema(Schema):
    queue_id = fields.Int(metadata={"description": "Queue identifier"})
    codebase = fields.Str(metadata={"description": "Codebase name"})
    campaign = fields.Str(metadata={"description": "Campaign"})
    context = fields.Raw(metadata={"description": "Run context"})  # type: ignore
    command = fields.Str(metadata={"description": "Command"})


class QueueQuerySchema(Schema):
    limit = fields.Int(metadata={"description": "maximum number of items"})


@docs(summary="List the queue")
@querystring_schema(QueueQuerySchema())
@response_schema(QueueItemSchema(many=True))
@routes.get("/queue", name="queue")
async def handle_queue(request):
    limit = request.query.get("limit")
    params = {}
    if limit is not None:
        try:
            params["limit"] = str(int(limit))
        except ValueError as e:
            raise web.HTTPBadRequest(text="limit must be an integer") from e
    url = URL(request.app["runner_url"]) / "queue"
    span = tracing.request_span(request)
    with span.new_child("runner:queue"):
        return await request_backend(request, "GET", url, "runner", params=params)


class ReviewSchema(Schema):
    verdict = fields.Str(
        validate=validate.OneOf(["approved", "rejected", "abstained", "reschedule"])
    )
    review_comment = fields.Str(data_key="review-comment")


@docs(summary="Review a run")
@form_schema(ReviewSchema())
@response_schema(ReviewSchema())
@routes.post("/run/{run_id}", name="run-update")
@use_kwargs(ReviewSchema(), locations=("form",))
async def handle_run_post(request, verdict=None, review_comment=None):
    from ...review import NoSuchRun, store_review

    async with request.config_dict["pool"].acquire() as conn:
        run_id = request.match_info["run_id"]

        check_logged_in(request)
        span = tracing.request_span(request)
        if verdict:
            with span.new_child("sql:update-run"):
                try:
                    user = request["user"]["email"]
                except KeyError:
                    user = request["user"]["name"]
                try:
                    await store_review(
                        conn,
                        request.app["http_client_session"],
                        request.app["runner_url"],
                        run_id,
                        verdict=verdict,
                        comment=review_comment,
                        reviewer=user,
                        is_qa_reviewer=is_qa_reviewer(request),
                    )
                except NoSuchRun as e:
                    raise web.HTTPNotFound(text=f"no run {run_id}") from e
        else:
            raise web.HTTPBadRequest(text="no verdict in the form")
        return web.json_response({"verdict": verdict, "review-comment": review_comment})


# TODO(jelmer): Drop this separate handler once
# https://github.com/maximdanilchenko/aiohttp-apispec/issues/139 is fixed;
# a handler shared between routes gets the other route's path parameters.
@docs(summary="Review a run")
@form_schema(ReviewSchema())
@response_schema(ReviewSchema())
@routes.post("/c/{codebase}/run/{run_id}", name="codebase-run-update")
async def handle_codebase_run_post(request):
    return await handle_run_post(request)


class ActiveRunSchema(Schema):
    id = fields.Str(metadata={"description": "Run identifier"})
    queue_id = fields.Int()
    codebase = fields.Str()
    campaign = fields.Str()
    change_set = fields.Str(allow_none=True)
    command = fields.Str()
    estimated_duration = fields.Float(
        allow_none=True, metadata={"description": "in seconds"}
    )
    current_duration = fields.Float(metadata={"description": "in seconds"})
    start_time = fields.DateTime()
    worker = fields.Str()
    worker_link = fields.Url(
        allow_none=True, metadata={"description": "only set for global links"}
    )
    vcs = fields.Dict()
    backchannel = fields.Dict()
    instigated_context = fields.Raw(allow_none=True)
    resume_from = fields.Str(allow_none=True)


class RunnerStatusSchema(Schema):
    processing = fields.List(fields.Nested(ActiveRunSchema))
    avoid_hosts = fields.List(fields.Str())
    rate_limit_hosts = fields.Dict(
        keys=fields.Str(),
        values=fields.DateTime(),
        metadata={"description": "rate limited hosts and when the limit expires"},
    )


@docs(summary="Retrieve the runner status")
@response_schema(RunnerStatusSchema())
@routes.get("/runner/status", name="runner-status")
async def handle_runner_status(request):
    url = URL(request.app["runner_url"]) / "status"
    span = tracing.request_span(request)
    with span.new_child("runner:status"):
        try:
            async with request.app["http_client_session"].get(url) as resp:
                status = await resp.json()
                if resp.status == 200:
                    status["processing"] = [
                        hide_private_worker_links(e) for e in status["processing"]
                    ]
                return web.json_response(status, status=resp.status)
        except ContentTypeError as e:
            return web.json_response(
                {"reason": f"runner returned error {e}"}, status=400
            )
        except ClientConnectorError as e:
            return web.json_response(
                {"reason": "unable to contact runner", "details": repr(e)}, status=502
            )


@docs(
    summary="List the log files of an active run",
    produces=["application/json", "text/plain", "text/html"],
    responses={"200": {"description": "array of log file names"}},
)
@routes.get("/active-runs/{run_id}/log/", name="run-log-list")
async def handle_runner_log_index(request):
    run_id = request.match_info["run_id"]
    url = URL(request.app["runner_url"]) / "log" / run_id
    span = tracing.request_span(request)
    with span.new_child("runner:log-list"):
        resp = await request_backend(request, "GET", url, "runner")
    if resp.status != 200:
        return resp
    ret = json.loads(resp.body)

    best_match = mimeparse.best_match(
        ["text/html", "application/json", "text/plain"],
        request.headers.get("Accept", "*/*"),
    )
    if best_match == "application/json":
        return web.json_response(ret)
    elif best_match == "text/plain":
        return web.Response(
            text="".join([line + "\n" for line in ret]), content_type="text/plain"
        )
    elif best_match == "text/html":
        text = await render_template_for_request(
            "log-index.html", request, {"contents": ret}
        )
        return web.Response(text=text, content_type="text/html")

    raise web.HTTPNotAcceptable()


@docs(summary="Kill an active run")
@response_schema(ActiveRunSchema(), 200, description="the killed run")
@response_schema(ReasonSchema(), 404, description="run is not active")
@response_schema(ErrorSchema(), 410, description="worker has no active run")
@response_schema(ErrorSchema(), 501, description="kill not supported")
@routes.post("/active-runs/{run_id}/kill", name="run-kill")
async def handle_runner_kill(request):
    span = tracing.request_span(request)
    with span.new_child("check-admin"):
        check_admin(request)
    run_id = request.match_info["run_id"]
    with span.new_child("runner:kill"):
        url = URL(request.app["runner_url"]) / "kill" / run_id
        return await request_backend(request, "POST", url, "runner")


@docs(
    summary="Retrieve a log file of an active run",
    produces=["text/plain"],
    responses={"200": {"description": "the log file"}},
)
@routes.get("/active-runs/{run_id}/log/{filename}", name="run-log")
async def handle_runner_log(request):
    run_id = request.match_info["run_id"]
    filename = request.match_info["filename"]
    span = tracing.request_span(request)
    with span.new_child("runner:log"):
        url = URL(request.app["runner_url"]) / "log" / run_id / filename
        try:
            resp = await request.app["http_client_session"].get(url)
        except ClientConnectorError:
            return web.Response(text="unable to contact runner", status=502)
        except asyncio.TimeoutError:
            return web.Response(text="timeout contacting runner", status=502)
        async with resp:
            response = web.StreamResponse(status=resp.status)
            response.content_type = "text/plain"
            response.content_length = resp.content_length
            await stream_body(request, response, resp.content.iter_chunked(CHUNK_SIZE))
            return response


class PublishDetailsSchema(Schema):
    codebase = fields.Str(allow_none=True)
    target_branch_url = fields.Str(allow_none=True)
    branch_name = fields.Str(allow_none=True)
    main_branch_revision = fields.Str(allow_none=True)
    revision = fields.Str(allow_none=True)
    mode = fields.Str()
    merge_proposal_url = fields.Str(allow_none=True)
    result_code = fields.Str()
    description = fields.Str(allow_none=True)


@docs(summary="Retrieve details of a publish attempt")
@response_schema(PublishDetailsSchema())
@routes.get("/publish/{publish_id}", name="publish-details")
async def handle_publish_id(request):
    publish_id = request.match_info["publish_id"]
    span = tracing.request_span(request)
    with span.new_child("publisher:publish"):
        url = URL(request.app["publisher_url"]) / "publish" / publish_id
        return await request_backend(request, "GET", url, "publisher")


class QueueAssignmentItemSchema(Schema):
    id = fields.Int()
    context = fields.Raw(allow_none=True)  # type: ignore
    command = fields.Str()
    estimated_duration = fields.Float(allow_none=True)
    campaign = fields.Str()
    refresh = fields.Bool()
    requester = fields.Str(allow_none=True)
    change_set = fields.Str(allow_none=True)
    codebase = fields.Str()


class PeekSchema(Schema):
    queue_item = fields.Nested(QueueAssignmentItemSchema)
    vcs_info = fields.Dict()
    build_config = fields.Dict(keys=fields.Str(), values=fields.Str())
    estimated_duration = fields.Int(
        allow_none=True, metadata={"description": "in seconds"}
    )


@docs(summary="Show the item that would be assigned next")
@response_schema(PeekSchema(), 201)
@routes.get("/active-runs/+peek")
async def handle_run_peek(request):
    span = tracing.request_span(request)
    url = URL(request.app["runner_url"]) / "active-runs/+peek"
    with span.new_child("forward-runner"):
        try:
            async with request.app["http_client_session"].get(url) as resp:
                if resp.status != 201:
                    try:
                        internal_error = await resp.json()
                    except ContentTypeError:
                        internal_error = await resp.text()
                    ret = {
                        "internal-status": resp.status,
                        "internal-result": internal_error,
                    }
                    if "reason" in internal_error:
                        ret["reason"] = internal_error["reason"]
                    return web.json_response(ret, status=400)
                assignment = await resp.json()
                return web.json_response(assignment, status=201)
        except (ClientConnectorError, ServerDisconnectedError) as e:
            return web.json_response(
                {"reason": f"unable to contact runner: {e}"}, status=502
            )
        except asyncio.TimeoutError as e:
            return web.json_response(
                {"reason": f"timeout contacting runner: {e}"}, status=502
            )


@docs(summary="List active runs")
@response_schema(ActiveRunSchema(many=True))
@routes.get("/active-runs", name="active-runs-list")
async def handle_list_active_runs(request):
    span = tracing.request_span(request)
    with span.new_child("runner:active-runs-list"):
        url = URL(request.app["runner_url"]) / "status"
        async with request.app["http_client_session"].get(url) as resp:
            if resp.status != 200:
                return web.json_response(await resp.json(), status=resp.status)
            status = await resp.json()
            return web.json_response(
                [hide_private_worker_links(e) for e in status["processing"]],
                status=200,
            )


@docs(summary="Retrieve an active run")
@response_schema(ActiveRunSchema())
@routes.get("/active-runs/{run_id}", name="active-run-get")
async def handle_get_active_run(request):
    run_id = request.match_info["run_id"]
    span = tracing.request_span(request)
    with span.new_child("runner:get-active-run"):
        url = URL(request.app["runner_url"]) / "status"
        async with request.app["http_client_session"].get(url) as resp:
            if resp.status != 200:
                return web.json_response(await resp.json(), status=resp.status)
            processing = (await resp.json())["processing"]
            for entry in processing:
                if entry["id"] == run_id:
                    return web.json_response(
                        hide_private_worker_links(entry), status=200
                    )
            return web.json_response({}, status=404)


def create_app(
    *, config, publisher_url, runner_url, db=None, git_url: Optional[str] = None
):
    app = web.Application(middlewares=[api_token_middleware])
    app["config"] = config
    app.router.add_routes(routes)
    if publisher_url:
        app.router.add_routes(publisher_routes)

    async def persistent_session(app):
        app["http_client_session"] = session = ClientSession()
        yield
        await session.close()

    app.cleanup_ctx.append(persistent_session)

    app["publisher_url"] = publisher_url
    app["runner_url"] = runner_url
    app["git_url"] = git_url
    # Otherwise, requests use the pool of the app that this one is added to.
    if db is not None:
        app["pool"] = db
    setup_aiojobs(app)
    setup_aiohttp_apispec(
        app=app,
        title="Janitor Cupboard API Documentation",
        version=version_string,
        url="/swagger.json",
        swagger_path="/docs",
    )
    return app
