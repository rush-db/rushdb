# Floo

[Floo](https://getfloo.com) runs production web apps and services for your
agent, with managed secrets, storage, and logs, through its
[MCP server](https://getfloo.com/docs/guides/mcp) and API. Connect your
agent to `https://api.getfloo.com/mcp` (Streamable HTTP, OAuth or an
`Authorization: Bearer` header with your Floo API key), then ask it to:

1. Create a service from the `rushdb/rushdb:3` image, exposing port **3000**.
2. Attach persistent storage at `/data`, so the data directory and its
   `config.yml` survive deploys and restarts.
3. Set `RUSHDB_TOKEN` as a secret (`openssl rand -hex 32`). Do not use the
   default token: the server refuses it anywhere but loopback.
4. Deploy, then open `https://<app>/health` on the service's Floo URL.

- Floo serves the HTTP API over HTTPS. The PostgreSQL wire port is not
  exposed publicly, so keep it on a private network or reach the node over
  the HTTP API, as with the [Render template](../render/).
- One service instance per data directory. Take backups as described in
  [Backup and restore](../../../docs/manual/operations/backup-and-restore.md).
- A clean stop drains requests and writes a checkpoint, so let the service
  stop gracefully instead of killing it.
