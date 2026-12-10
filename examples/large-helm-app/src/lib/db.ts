import pg from "pg"
import { log } from "./service.ts"

/**
 * The Postgres pool. It reads PGHOST, PGPORT, PGDATABASE, PGUSER and PGPASSWORD from the
 * environment, so the password is never part of a URL.
 */
export function connectPool() {
  // A hung Postgres must fail requests and /healthz within 2s, not pile them up on the pool.
  const pool = new pg.Pool({ connectionTimeoutMillis: 2000, query_timeout: 5000, max: 5 })
  // An idle client that loses its connection must not crash the process; the next query reconnects.
  pool.on("error", error => log("warn", `postgres idle client error: ${error.message}`))
  return pool
}

// Every service that uses Postgres runs this at start, so none depends on another starting first.
// The advisory lock serializes services and replicas starting together.
export async function migrate(pool: pg.Pool) {
  const client = await pool.connect()
  try {
    await client.query("begin")
    await client.query("select pg_advisory_xact_lock(hashtext('acme.schema'))")
    await client.query("create extension if not exists vector")
    await client.query(`create table if not exists documents (
      id integer generated always as identity primary key,
      text text not null,
      status text not null default 'queued',
      answer text,
      embedding vector,
      embedding_model text,
      created_at timestamptz not null default now(),
      embedded_at timestamptz,
      requeued_at timestamptz
    )`)
    await client.query(`create table if not exists scheduler_runs (
      id integer generated always as identity primary key,
      started_at timestamptz not null default now(),
      requeued integer not null
    )`)
    await client.query("commit")
    client.release()
  } catch (error) {
    client.release(error as Error)
    throw error
  }
}

/** pgvector's text form of a vector. */
export function vectorLiteral(embedding: number[]) {
  return `[${embedding.join(",")}]`
}
