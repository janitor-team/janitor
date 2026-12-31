import asyncio
from collections.abc import AsyncGenerator
from pathlib import Path

import asyncpg
import pytest
import pytest_asyncio
import testing.postgresql

from janitor.state import create_pool

pytest_plugins = ["aiohttp"]

_SCHEMA_DIR = Path(__file__).resolve().parent.parent / "schema"


async def _load_schema_async(dsn: str) -> None:
    conn = await asyncpg.connect(dsn)
    try:
        await conn.execute((_SCHEMA_DIR / "state.sql").read_text())
        await conn.execute((_SCHEMA_DIR / "debian" / "debian.sql").read_text())
    finally:
        await conn.close()


def _load_schema(postgresql: testing.postgresql.Postgresql) -> None:
    asyncio.run(_load_schema_async(postgresql.url()))


@pytest.fixture(scope="session")
def postgresql_factory():
    factory = testing.postgresql.PostgresqlFactory(
        cache_initialized_db=True, on_initialized=_load_schema
    )
    try:
        yield factory
    finally:
        factory.clear_cache()


@pytest_asyncio.fixture()
async def db(postgresql_factory):
    with postgresql_factory() as postgresql:
        pool = await create_pool(postgresql.url())
        try:
            yield pool
        finally:
            await pool.close()


@pytest_asyncio.fixture()
async def con(db: asyncpg.Pool) -> AsyncGenerator[asyncpg.Connection, None]:
    async with db.acquire() as con:
        yield con


async def _insert_codebase(conn, name):
    await conn.execute(
        "INSERT INTO codebase (name, branch_url, url) VALUES ($1, $2, $2)",
        name,
        f"https://example.com/{name}.git",
    )


async def _insert_run(
    conn,
    *,
    run_id,
    codebase,
    campaign="mycampaign",
    start_time,
    finish_time,
    result_code="success",
    description=None,
):
    await conn.execute(
        "INSERT INTO change_set (id, campaign) VALUES ($1, $2)", run_id, campaign
    )
    await conn.execute(
        "INSERT INTO run (id, command, result_code, start_time, finish_time, "
        "main_branch_revision, revision, result, campaign, vcs_type, branch_url, "
        "subpath, logfilenames, value, change_set, codebase, description) "
        "VALUES ($1, 'true', $7, $2, $3, 'revid', 'revid', '{}', $4, "
        "'git', $5, '', '{}', 1, $1, $6, $8)",
        run_id,
        start_time,
        finish_time,
        campaign,
        f"https://example.com/{codebase}.git",
        codebase,
        result_code,
        description,
    )


async def raw_head(client, path):
    """Send a HEAD request, and return any body too, which HTTP clients ignore."""
    reader, writer = await asyncio.open_connection(client.host, client.port)
    writer.write(
        f"HEAD {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".encode()
    )
    head, body = (await reader.read()).split(b"\r\n\r\n", 1)
    writer.close()
    await writer.wait_closed()
    status_line, *header_lines = head.decode().split("\r\n")
    headers = dict(line.split(": ", 1) for line in header_lines)
    return int(status_line.split()[1]), headers, body


async def test_db_returns_janitor_db(db) -> None:
    assert isinstance(db, asyncpg.Pool)
