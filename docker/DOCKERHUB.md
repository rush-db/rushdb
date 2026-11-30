**The database for AI.** Graph, vector and analytics on the same records. Every write keeps a live schema of labels, fields and values, so agents query real fields instead of guessing.

Bring data in the way you have it: nested JSON, CSV, SQL `INSERT`, Cypher or Mongo-style writes. RushDB stores it as typed records linked into a graph, and the same records answer relationship queries, vector and full-text search, and aggregations, so there is no second store to keep in sync. Connect over HTTP, the PostgreSQL wire protocol, Bolt, gRPC or MCP, from the SDKs or any PostgreSQL client. One Rust binary, Apache-2.0.

- **Graph:** nested JSON becomes linked records. Filter across relationships and follow typed, directed relationships in one query.
- **Vector and full-text search:** vector (exact and HNSW), BM25 full-text and hybrid search, filtered by the same graph predicates.
- **Analytics:** count, sum, average, min and max with `groupBy`, or plain SQL with `GROUP BY` over the PostgreSQL wire protocol.

## Quick start

```bash
docker run -d --name rushdb \
  -p 127.0.0.1:3000:3000 -p 127.0.0.1:5432:5432 \
  -v rushdb-data:/data \
  -e RUSHDB_TOKEN="$(openssl rand -hex 32)" \
  rushdb/rushdb
```

Then use the token with the HTTP API on `http://127.0.0.1:3000`, the SDKs (`pip install rushdb`, `npm install @rushdb/javascript-sdk`), or any PostgreSQL client. Labels are tables:

```bash
PGPASSWORD="<your token>" psql \
  "host=127.0.0.1 port=5432 user=rushdb dbname=rushdb sslmode=disable" \
  -c "SELECT name, role FROM employee"
```

## Configuration

| | |
|---|---|
| `RUSHDB_TOKEN` | **Required.** Inside the container the server listens on all interfaces, and it refuses to start there with the default token. |
| `/data` | Volume holding all data. Mount a named volume or a host directory. |
| `3000` | HTTP API. |
| `5432` | PostgreSQL wire protocol. |
| `RUSHDB_TLS_CERT` / `RUSHDB_TLS_KEY` | Serve TLS directly from a mounted certificate. |

- The entrypoint is `rushdb serve`, so arguments after the image name are server options, for example `rushdb/rushdb --languages sql,cypher,gql --bolt-port 7687`.
- The image allows cleartext transports off loopback, because which ports are published is decided by `docker run -p`. Publish to `127.0.0.1` as above, or put TLS in front before exposing a port to a network.
- Runs as a non-root user (uid 65532) on a distroless base. The health check runs `rushdb health`.

## Tags

- `3.0.16`: an exact release.
- `3.0`, `3`: the latest release in that line.
- `latest`: the newest release.

Platforms: `linux/amd64`, `linux/arm64`. Also published as `ghcr.io/rush-db/rushdb`. Images are signed with Sigstore and carry an SBOM and build provenance.

## Links

- Docs: https://docs.rushdb.com
- Installation and Docker: https://docs.rushdb.com/engine/getting-started/installation/
- Source and issues: https://github.com/rush-db/rushdb
- Managed service: https://app.rushdb.com
