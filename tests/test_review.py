from datetime import timedelta

import aiohttp_jinja2
import pytest
from aiohttp import web
from aiohttp.test_utils import unused_port
from bs4 import BeautifulSoup
from yarl import URL

from janitor import utcnow
from janitor.config import read_string as read_config_string
from janitor.site import TEMPLATE_ENV
from janitor.site.cupboard import (
    REVIEW_FORM_VERDICTS,
    create_app,
    get_review_progress,
    iter_needs_review,
    parse_review_form,
)
from janitor.site.cupboard.review import VERDICT_LABELS, needs_review_url, reviewed_run

from .test_cupboard import _insert_codebase, _insert_run, _user_middleware
from .test_vcs import BZR_REVISION, GIT_REVISION, OLD_REVID, start_vcs_store

REVIEWER_EMAIL = "reviewer@example.com"
REVIEWER = {"email": REVIEWER_EMAIL, "name": "Reviewer", "groups": []}


async def create_publishable_client(aiohttp_client, db, extra_config=""):
    app = create_app(
        config=read_config_string("oauth2_provider {}\n" + extra_config),
        publisher_url=None,
        runner_url=None,
        differ_url=None,
        db=db,
    )
    port = unused_port()
    app["external_url"] = URL(f"http://127.0.0.1:{port}/")
    aiohttp_jinja2.get_env(app).globals.update(TEMPLATE_ENV)
    app.middlewares.insert(0, _user_middleware(REVIEWER))
    return await aiohttp_client(app, server_kwargs={"port": port})


async def insert_review_run(
    conn,
    run_id,
    *,
    codebase="foo",
    campaign="mycampaign",
    mode="build-only",
    value=1,
    publish_status="needs-manual-review",
):
    await conn.execute(
        "INSERT INTO named_publish_policy (name, per_branch_policy) VALUES "
        "($1, ARRAY[ROW('main', $2, NULL)::branch_publish_policy]) "
        "ON CONFLICT DO NOTHING",
        mode,
        mode,
    )
    await _insert_codebase(conn, codebase)
    await conn.execute(
        "INSERT INTO candidate (campaign, command, codebase, publish_policy) "
        "VALUES ($1, 'true', $2, $3)",
        campaign,
        codebase,
        mode,
    )
    now = utcnow()
    await _insert_run(
        conn,
        run_id=run_id,
        codebase=codebase,
        campaign=campaign,
        start_time=now - timedelta(minutes=30),
        finish_time=now,
    )
    # No VCS is set up here, so the evaluate page would fail on vcs_managers["git"].
    await conn.execute(
        "UPDATE run SET vcs_type = NULL, value = $2, publish_status = $3 WHERE id = $1",
        run_id,
        value,
        publish_status,
    )
    await conn.execute(
        "INSERT INTO new_result_branch (run_id, role, remote_name, base_revision, "
        "revision) VALUES ($1, 'main', 'main', 'base', 'revid')",
        run_id,
    )


async def test_review_refill_url(aiohttp_client, db):
    client = await create_publishable_client(aiohttp_client, db)
    async with db.acquire() as conn:
        for run_id, codebase, campaign, mode, value, publish_status in [
            ("run-a", "foo", "campaign-a", "propose", 3, "needs-manual-review"),
            ("run-b", "bar", "campaign-b", "propose", 2, "needs-manual-review"),
            ("run-c", "baz", "campaign-c", "propose", 1, "needs-manual-review"),
            ("run-d", "qux", "campaign-b", "build-only", 0, "needs-manual-review"),
            ("run-e", "quux", "campaign-b", "propose", 4, "needs-manual-review"),
            ("run-f", "corge", "campaign-b", "propose", 1, "unknown"),
        ]:
            await insert_review_run(
                conn,
                run_id,
                codebase=codebase,
                campaign=campaign,
                mode=mode,
                value=value,
                publish_status=publish_status,
            )
        # Runs the reviewer has already reviewed are not offered again.
        await conn.execute(
            "INSERT INTO review (run_id, reviewer, verdict) "
            "VALUES ('run-e', $1, 'approved')",
            REVIEWER["email"],
        )

    def refill_url(path, publishable_only="true", required_only="true"):
        return (
            f"/cupboard/api/{path}?required_only={required_only}"
            f"&publishable_only={publishable_only}"
        )

    for campaigns, publishable_only, required_only, url, expected in [
        (None, True, True, refill_url("needs-review"), ["run-a", "run-b", "run-c"]),
        ([], True, True, refill_url("needs-review"), ["run-a", "run-b", "run-c"]),
        (
            None,
            False,
            True,
            refill_url("needs-review", "false"),
            ["run-a", "run-b", "run-c", "run-d"],
        ),
        (
            ["campaign-b"],
            True,
            True,
            refill_url("campaign-b/needs-review"),
            ["run-b"],
        ),
        (
            ["campaign-b"],
            True,
            False,
            refill_url("campaign-b/needs-review", required_only="false"),
            ["run-b", "run-f"],
        ),
        (
            ["campaign-b"],
            False,
            True,
            refill_url("campaign-b/needs-review", "false"),
            ["run-b", "run-d"],
        ),
        (
            ["campaign-a", "campaign-b"],
            True,
            True,
            refill_url("needs-review"),
            ["run-a", "run-b", "run-c"],
        ),
    ]:
        assert (
            needs_review_url(
                campaigns,
                publishable_only=publishable_only,
                required_only=required_only,
            )
            == url
        )
        resp = await client.get(url)
        assert resp.status == 200
        assert [entry["id"] for entry in await resp.json()] == expected


async def test_review_progress(db):
    me = REVIEWER_EMAIL
    async with db.acquire() as conn:
        assert await get_review_progress(conn, required_only=True, reviewer=me) == (
            0,
            0,
        )
        for run_id, campaign, mode, publish_status, reviewers in [
            ("todo", "campaign-a", "propose", "needs-manual-review", []),
            ("mine", "campaign-a", "propose", "approved", [me]),
            ("abstained", "campaign-a", "propose", "needs-manual-review", [me]),
            ("settled", "campaign-b", "propose", "rejected", ["other"]),
            ("second", "campaign-b", "propose", "needs-manual-review", ["other"]),
            ("not-required", "campaign-b", "propose", "approved", []),
            ("unpublishable", "campaign-b", "build-only", "needs-manual-review", []),
        ]:
            await insert_review_run(
                conn,
                run_id,
                codebase=run_id,
                campaign=campaign,
                mode=mode,
                publish_status=publish_status,
            )
            for reviewer_email in reviewers:
                await conn.execute(
                    "INSERT INTO review (run_id, reviewer, verdict) "
                    "VALUES ($1, $2, 'abstained')",
                    run_id,
                    reviewer_email,
                )

        for campaigns, publishable_only, required_only, reviewer, expected in [
            (None, True, True, me, (3, 5)),
            (None, False, True, me, (3, 6)),
            (None, True, False, me, (2, 6)),
            (["campaign-a"], True, True, me, (2, 3)),
            (["campaign-b"], True, True, me, (1, 2)),
            (None, True, True, None, (2, 5)),
            (None, False, False, None, (0, 7)),
        ]:
            reviewed, total = await get_review_progress(
                conn,
                campaigns=campaigns,
                publishable_only=publishable_only,
                required_only=required_only,
                reviewer=reviewer,
            )
            assert (reviewed, total) == expected
            assert (
                len(
                    await iter_needs_review(
                        conn,
                        campaigns=campaigns,
                        publishable_only=publishable_only,
                        required_only=required_only,
                        reviewer=reviewer,
                    )
                )
                == total - reviewed
            )


def shown_run(text):
    soup = BeautifulSoup(text, "html.parser")
    return [field["value"] for field in soup.find_all("input", id="run-id")]


async def test_review_post_keeps_required_only(aiohttp_client, db):
    client = await create_publishable_client(aiohttp_client, db)
    async with db.acquire() as conn:
        for run_id, codebase, value, publish_status in [
            ("run-x", "foo", 2, "unknown"),
            ("run-a", "baz", 1, "needs-manual-review"),
        ]:
            await insert_review_run(
                conn,
                run_id,
                codebase=codebase,
                mode="propose",
                value=value,
                publish_status=publish_status,
            )

    resp = await client.post("/cupboard/review", data={"publishable_only": "true"})
    assert resp.status == 200
    assert shown_run(await resp.text()) == ["run-a"]

    resp = await client.post(
        "/cupboard/review", data={"required_only": "false", "publishable_only": "true"}
    )
    assert resp.status == 200
    assert shown_run(await resp.text()) == ["run-x"]


async def test_review_post_publishable_only_unchecked(aiohttp_client, db):
    client = await create_publishable_client(aiohttp_client, db)
    async with db.acquire() as conn:
        await insert_review_run(conn, "somerun")

    resp = await client.get("/cupboard/review?required_only=false")
    assert shown_run(await resp.text()) == []

    for name in ["publishable_only", "required_only"]:
        resp = await client.get("/cupboard/review", params={name: "maybe"})
        assert resp.status == 422
        assert await resp.json() == {name: ["Not a valid boolean."]}
        resp = await client.post("/cupboard/review", data={name: "maybe"})
        assert resp.status == 422
        assert await resp.json() == {name: ["Not a valid boolean."]}

    resp = await client.post("/cupboard/review", data={"publishable_only": "true"})
    assert resp.status == 200
    assert shown_run(await resp.text()) == []

    resp = await client.post("/cupboard/review", data={"run_id": "somerun"})
    assert resp.status == 200
    assert shown_run(await resp.text()) == ["somerun"]

    resp = await client.post(
        "/cupboard/review", data={"run_id": "somerun", "verdict": "Bogus"}
    )
    assert resp.status == 422
    assert await resp.json() == {
        "verdict": ["Must be one of: Approve, Reject, Reschedule, Abstain."]
    }


@pytest.mark.parametrize("verdict", ["Approve", "Reject", "Reschedule", "Abstain"])
async def test_review_post_unknown_run(aiohttp_client, db, verdict):
    client = await create_publishable_client(aiohttp_client, db)
    resp = await client.post("/cupboard/review", data={"verdict": verdict})
    assert (resp.status, await resp.text()) == (400, "no run_id in the form")
    resp = await client.post(
        "/cupboard/review", data={"run_id": "missing", "verdict": verdict}
    )
    assert (resp.status, await resp.text()) == (404, "no run missing")


async def test_reviewed_run(db):
    async with db.acquire() as conn:
        await insert_review_run(conn, "run-a", codebase="foo")
        await insert_review_run(conn, "run-b", codebase="bar", campaign="other")
        assert await reviewed_run(conn, "run-a", "approved") == {
            "run_id": "run-a",
            "codebase": "foo",
            "campaign": "mycampaign",
            "verdict": "approved",
        }
        assert await reviewed_run(conn, "run-b", "reschedule") == {
            "run_id": "run-b",
            "codebase": "bar",
            "campaign": "other",
            "verdict": "reschedule",
        }


def test_verdict_labels_cover_form_verdicts():
    # The review page looks up the label of every verdict the form can send.
    assert set(VERDICT_LABELS) == set(REVIEW_FORM_VERDICTS.values())


def test_parse_review_form_reschedule():
    assert parse_review_form({"verdict": "Reschedule"}) == ("reschedule", None)


def test_parse_review_form_comment():
    assert parse_review_form({"verdict": "Reject", "review_comment": "broken"}) == (
        "rejected",
        "broken",
    )


def test_parse_review_form_empty_comment():
    assert parse_review_form({"verdict": "Approve", "review_comment": ""}) == (
        "approved",
        None,
    )


async def test_review_ignores_host_header(aiohttp_client, aiohttp_server, db):
    contacted = []

    async def attacker(request):
        contacted.append(request.path)
        return web.Response(text="<script>evil</script>")

    attacker_app = web.Application()
    attacker_app.router.add_get("/{tail:.*}", attacker)
    server = await aiohttp_server(attacker_app)
    client = await create_publishable_client(aiohttp_client, db)
    async with db.acquire() as conn:
        await insert_review_run(conn, "somerun")

    resp = await client.get(
        "/cupboard/review?publishable_only=false&required_only=false",
        headers={"Host": f"{server.host}:{server.port}"},
    )
    assert resp.status == 200
    assert contacted == []
    soup = BeautifulSoup(await resp.text(), "html.parser")
    command = soup.select_one("#evaluate #command")
    assert command is not None
    assert command.get_text() == "true"


@pytest.mark.parametrize(
    "vcs_type,store_revision",
    [("git", GIT_REVISION), ("bzr", BZR_REVISION)],
)
async def test_evaluate_lists_revisions(
    aiohttp_client, aiohttp_server, db, vcs_type, store_revision
):
    store_url = await start_vcs_store(aiohttp_server, [store_revision])
    client = await create_publishable_client(
        aiohttp_client, db, f'{vcs_type}_location: "{store_url}"\n'
    )
    async with db.acquire() as conn:
        await _insert_codebase(conn, "foo")
        now = utcnow()
        await _insert_run(
            conn,
            run_id="run1",
            codebase="foo",
            start_time=now - timedelta(minutes=30),
            finish_time=now,
        )
        await conn.execute("UPDATE run SET vcs_type = $1 WHERE id = 'run1'", vcs_type)
        await conn.execute(
            "INSERT INTO new_result_branch (run_id, role, remote_name, base_revision, "
            "revision) VALUES ('run1', 'main', 'main', $1, $2)",
            OLD_REVID.decode(),
            store_revision["revision-id"],
        )

    resp = await client.get("/cupboard/evaluate/run1")
    assert resp.status == 200
    soup = BeautifulSoup(await resp.text(), "html.parser")
    revision = soup.select_one("#revisions-main li")
    link = revision.a["href"] if revision.a else None
    assert link == store_revision.get("link")
    message = store_revision["message"].strip()
    assert " ".join(revision.get_text(" ").split()) == (
        f"{store_revision['revision-id']} : {message}"
    )
