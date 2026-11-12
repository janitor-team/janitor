#!/usr/bin/python3

import html
import logging
from asyncio import TimeoutError

import asyncpg
from aiohttp import ClientConnectorError, ClientResponseError, web
from breezy.revision import NULL_REVISION
from yarl import URL

from janitor import state, tracing
from janitor.vcs import VcsRequestFailed

from ..common import PAGE_SIZE, page_links, render_template_for_request
from . import get_review_progress, iter_needs_review


async def generate_rejected(
    conn, config, url: URL, page: int, campaign=None, page_size: int = PAGE_SIZE
):
    if campaign is None:
        campaigns = [c.name for c in config.campaign]
    else:
        campaigns = [campaign]

    runs = await conn.fetch(
        "SELECT id, campaign, codebase FROM last_unabsorbed_runs AS run "
        "WHERE publish_status = 'rejected' AND campaign = ANY($1::text[]) "
        # Runs that failed are marked rejected too, without a review.
        "AND EXISTS (SELECT FROM review WHERE review.run_id = run.id "
        "AND review.verdict = 'rejected') "
        "ORDER BY finish_time DESC, id LIMIT $2 OFFSET $3",
        campaigns,
        page_size + 1,
        (page - 1) * page_size,
    )
    has_next = len(runs) > page_size
    runs = runs[:page_size]

    reviews: dict[str, list[asyncpg.Record]] = {}

    for row in await conn.fetch(
        "SELECT * FROM review WHERE run_id = ANY($1::text[])",
        [run["id"] for run in runs],
    ):
        reviews.setdefault(row["run_id"], []).append(row)

    return {
        "runs": runs,
        "campaign": campaign,
        "reviews": reviews,
        **page_links(url, page, has_next),
    }


# How the review page starts the line about the verdict it has just saved.
VERDICT_LABELS = {
    "approved": "You approved the previous run,",
    "rejected": "You rejected the previous run,",
    "reschedule": "You rescheduled the previous run,",
    "abstained": "You abstained on the previous run,",
}


async def reviewed_run(conn, run_id, verdict):
    """Return the run a verdict was just saved for, as the review page shows it."""
    run = await conn.fetchrow(
        "SELECT id AS run_id, codebase, campaign FROM run WHERE id = $1", run_id
    )
    return dict(run, verdict=verdict)


def needs_review_url(campaigns, *, publishable_only, required_only):
    """Return the needs-review URL the review page refills from.

    That is the campaign's URL when the page is for one campaign, and the URL
    for all campaigns otherwise.
    """
    api_url = URL("/cupboard/api")
    if campaigns and len(campaigns) == 1:
        path = api_url / campaigns[0] / "needs-review"
    else:
        path = api_url / "needs-review"
    query = {
        "required_only": "true" if required_only else "false",
        "publishable_only": "true" if publishable_only else "false",
    }
    return str(path.with_query(query))


async def generate_review(
    db,
    request,
    client,
    differ_url,
    vcs_managers,
    campaigns=None,
    publishable_only=True,
    required_only=None,
    limit=100,
    reviewed=None,
):
    span = tracing.request_span(request)

    if request.get("user"):
        reviewer = request["user"].get("email")
    else:
        reviewer = None

    # The evaluate page below may be on this site and need a connection too,
    # so don't hold on to this one.
    async with db.acquire() as conn:
        with span.new_child("sql:needs-review"):
            entries = await iter_needs_review(
                conn,
                limit=limit,
                campaigns=campaigns,
                publishable_only=publishable_only,
                required_only=required_only,
                reviewer=reviewer,
            )
        with span.new_child("sql:review-progress"):
            reviewed_count, total_count = await get_review_progress(
                conn,
                campaigns=campaigns,
                publishable_only=publishable_only,
                required_only=required_only,
                reviewer=reviewer,
            )
    if not entries:
        return await render_template_for_request(
            "cupboard/review-done.html",
            request,
            {
                "publishable_only": publishable_only,
                "reviewed": reviewed,
                "reviewed_count": reviewed_count,
                "total_count": total_count,
                "verdict_labels": VERDICT_LABELS,
            },
        )

    (
        run_id,
        codebase,
        campaign,
    ) = entries.pop(0)

    evaluate_url = request.app["evaluate_url"]
    if evaluate_url is None:
        evaluate_url = request.app.router["cupboard-default-evaluate"].url_for(
            run_id="RUN_ID"
        )

    try:
        async with request.app["http_client_session"].get(
            str(request.app["external_url"].join(URL(evaluate_url))).replace(
                "RUN_ID", run_id
            ),
            raise_for_status=True,
        ) as resp:
            evaluate = await resp.text()
    except (ClientConnectorError, ClientResponseError) as e:
        evaluate = html.escape(f"Unable to retrieve evaluation: {e}")

    kwargs = {
        "review_instructions_url": request.app.get("review_instructions_url"),
        "codebase": codebase,
        "run_id": run_id,
        "campaign": campaign,
        "campaigns": campaigns,
        "evaluate": evaluate,
        "evaluate_url": str(evaluate_url),
        "publishable_only": publishable_only,
        "required_only": required_only,
        "needs_review_url": needs_review_url(
            campaigns, publishable_only=publishable_only, required_only=required_only
        ),
        "reviewed": reviewed,
        "reviewed_count": reviewed_count,
        "total_count": total_count,
        "verdict_labels": VERDICT_LABELS,
        "todo": [
            {
                "codebase": entry["codebase"],
                "id": entry["id"],
                "campaign": entry["campaign"],
            }
            for entry in entries
        ],
    }
    return await render_template_for_request("cupboard/review.html", request, kwargs)


async def generate_evaluate(
    db, vcs_managers, http_client_session, differ_url, run_id, span, *, root=""
):
    async with db.acquire() as conn:
        run = await conn.fetchrow(
            "SELECT codebase, array(SELECT row(role, remote_name, base_revision, revision) "
            "FROM new_result_branch WHERE run_id = id) AS result_branches, vcs_type, main_branch_revision, "
            "finish_time, value, command, campaign FROM run WHERE id = $1",
            run_id,
        )
    if run is None:
        raise web.HTTPNotFound(text=f"No run with id {run_id!r}")

    async def show_diff(role):
        try:
            (remote_name, base_revid, revid) = state.get_result_branch(
                run["result_branches"], role
            )
        except KeyError:
            return ""
        external_url = f"{root}/api/run/{run_id}/diff?role={role}"
        if run["vcs_type"] is None:
            return "no vcs known"
        if revid is None:
            return "Branch deleted"
        try:
            with span.new_child("vcs-diff"):
                return (
                    await vcs_managers[run["vcs_type"]].get_diff(
                        run["codebase"],
                        base_revid.encode("utf-8") if base_revid else NULL_REVISION,
                        revid.encode("utf-8"),
                    )
                ).decode("utf-8", "replace")
        except VcsRequestFailed as e:
            return f"Unable to retrieve diff; error {e.status or e}"
        except NotImplementedError as e:
            return str(e)
        except TimeoutError:
            return f"Timeout while retrieving diff; see it at {external_url}"

    async def get_revision_info(role):
        try:
            (remote_name, base_revid, revid) = state.get_result_branch(
                run["result_branches"], role
            )
        except KeyError:
            return []

        if base_revid == revid:
            return []
        if run["vcs_type"] is None:
            logging.warning("No vcs known for run %s", run_id)
            return []
        if revid is None:
            return []
        old_revid = base_revid.encode("utf-8") if base_revid else NULL_REVISION
        new_revid = revid.encode("utf-8")
        try:
            return await vcs_managers[run["vcs_type"]].get_revision_info(
                run["codebase"], old_revid, new_revid
            )
        except VcsRequestFailed as e:
            logging.warning("Unable to retrieve commit info: %s", e)
            return []
        except TimeoutError:
            logging.warning("Timeout while retrieving commit info")
            return []

    return {
        "run_id": run_id,
        "finish_time": run["finish_time"],
        "campaign": run["campaign"],
        "branches": run["result_branches"],
        "value": run["value"],
        "command": run["command"],
        "show_diff": show_diff,
        "get_revision_info": get_revision_info,
    }
