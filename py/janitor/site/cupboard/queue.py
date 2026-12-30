#!/usr/bin/python3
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

import shlex
from collections.abc import AsyncIterator, Iterator
from datetime import datetime, timedelta, timezone
from typing import Any

import asyncpg

from ... import utcnow
from ...queue import Queue, QueueItem

BUCKET_DESCRIPTIONS = {
    "update-existing-mp": "Runs that update an open merge proposal",
    "manual": "Runs that a user asked for",
    "control": "Builds without changes, to compare other runs against",
    "hook": "Runs for a push that a webhook reported",
    "reschedule": "Runs that are repeated in bulk, such as after reprocessing logs",
    "update-new-mp": "Runs to redo because publishing the previous one failed",
    "missing-deps": "Runs that provide a dependency another run is missing",
    "default": "Runs that the scheduler added",
}


def _naive_utc(ts: str) -> datetime:
    return datetime.fromisoformat(ts).astimezone(timezone.utc).replace(tzinfo=None)


def get_processing(answer: dict[str, Any]) -> Iterator[dict[str, Any]]:
    for entry in answer["processing"]:
        entry = dict(entry.items())
        if entry.get("estimated_duration"):
            entry["estimated_duration"] = timedelta(seconds=entry["estimated_duration"])
        if entry.get("start_time"):
            entry["start_time"] = _naive_utc(entry["start_time"])
            entry["current_duration"] = utcnow() - entry["start_time"]
        if entry.get("last-keepalive"):
            entry["keepalive_age"] = timedelta(seconds=entry["keepalive_age"])
        yield entry


async def iter_queue_items_with_last_run(
    db: asyncpg.pool.Pool, queue: Queue, limit: int, offset: int = 0
):
    async with db.acquire() as conn:
        items = []
        qs = []
        vals = []
        async for item in queue.iter_queue(limit=limit, offset=offset):
            items.append(item)
            vals.append(item.codebase)
            vals.append(item.campaign)
            qs.append(f"(codebase = ${len(vals) - 1} AND campaign = ${len(vals)})")

        runs = {}
        if qs:
            for row in await conn.fetch(
                "SELECT codebase, campaign, id, result_code, failure_transient FROM last_runs "
                "WHERE ({})".format(" OR ".join(qs)),
                *vals,
            ):
                runs[(row["codebase"], row["campaign"])] = dict(row)

    for item in items:
        yield (item, runs.get((item.codebase, item.campaign)))


async def get_queue(
    db: asyncpg.pool.Pool, queue: Queue, limit: int, offset: int = 0
) -> AsyncIterator[tuple[QueueItem, Any, str]]:
    async for queue_item, row in iter_queue_items_with_last_run(
        db, queue, limit=limit, offset=offset
    ):
        command = shlex.split(queue_item.command)
        while command and "=" in command[0]:
            command.pop(0)
        expecting = None
        if command:
            description = " ".join(command)
        else:
            description = "no-op"
        if expecting is not None:
            description += ", " + expecting
        if queue_item.refresh:
            description += " (from scratch)"
        yield (queue_item, row, description)


async def write_queue(
    db: asyncpg.pool.Pool,
    limit=None,
    queue_status=None,
    offset=0,
):
    if queue_status:
        processing = get_processing(queue_status)
        active_queue_ids = set([p["queue_id"] for p in queue_status["processing"]])
        avoid_hosts = queue_status["avoid_hosts"]
        rate_limit_hosts = {
            host: _naive_utc(ts)
            for (host, ts) in queue_status["rate_limit_hosts"].items()
        }
    else:
        processing = iter([])
        active_queue_ids = set()
        avoid_hosts = None
        rate_limit_hosts = None
    async with db.acquire() as conn:
        queue = Queue(conn)
        return {
            "queue": [x async for x in get_queue(db, queue, limit, offset)],
            "buckets": await queue.get_buckets(),
            "bucket_descriptions": BUCKET_DESCRIPTIONS,
            "active_queue_ids": active_queue_ids,
            "processing": processing,
            "avoid_hosts": avoid_hosts,
            "rate_limit_hosts": rate_limit_hosts,
        }
