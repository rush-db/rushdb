# CLI

RushDB ships as one binary, `rushdb`. It runs the database server
(`rushdb serve`), runs a persistent local node with one command
(`rushdb up`), and checks whether a node is up (`rushdb health`). This page
covers `rushdb up` and how it relates to `rushdb serve`. It is for developers
who want a database running on their machine with one command.

> **Note:** `rushdb` is not an interactive query shell. To run queries, use the
> [HTTP API](http-api.md) (for example with `curl`), `psql` over the
> [PostgreSQL wire protocol](postgresql-wire.md), or a Bolt client.

## Commands

```text
$ rushdb --help
RushDB, the LMPG database

Usage: rushdb <COMMAND>

Commands:
  serve   Run the database server. Without `--data-dir` the node is in memory
  up      Run a persistent local node: `serve` with a `./.rushdb` data directory (`./.rushdb/data` when `./.rushdb` holds this binary) and, once it is ready, a welcome with its addresses and next steps. Takes every `serve` option
  health  Check that a node is up: exits 0 when `GET /health` answers 200
  help    Print this message or the help of the given subcommand(s)

Options:
  -h, --help     Print help
  -V, --version  Print version
```

### `rushdb up`

Starts a persistent, single-node server in the foreground. It is
`rushdb serve` with two differences: the data directory defaults to
`./.rushdb` instead of memory (`./.rushdb/data` when `./.rushdb` holds the
`rushdb` binary itself, as `~/.rushdb` does after `install.sh`), and once the node
has opened its store and listens it prints a welcome: where the node
listens, next steps, and a setup prompt to paste into a coding agent. It
takes every `rushdb serve` option and environment variable.

```bash
rushdb up --data-dir ~/rushdb-data
```

```text
   ____            _     ____  ____
  |  _ \ _   _ ___| |__ |  _ \| __ )
  | |_) | | | / __| '_ \| | | |  _ \
  |  _ <| |_| \__ \ | | | |_| | |_) |
  |_| \_\\__,_|___/_| |_|____/|____/   3.0.18 · up and running

  HTTP      http://127.0.0.1:3000          Data   /home/me/rushdb-data
  Postgres  postgresql://127.0.0.1:5432    Token  local-token (default)

  → Connect your agent    https://docs.rushdb.com/connect/mcp/
  → Quickstart            https://docs.rushdb.com/engine/getting-started/quickstart/
  → Check it's ready      rushdb health --ready

  Paste this into your coding agent:

  ┌───────────────────────────────────────────────────────────────┐
  │ Use RushDB as this project's database.                        │
  │ 1. Install the MCP server @rushdb/mcp-server in direct mode:  │
  │    RUSHDB_MODE=direct                                         │
  │    RUSHDB_ENGINE_URL=http://127.0.0.1:3000                    │
  │    RUSHDB_ENGINE_TOKEN=local-token                            │
  │ 2. Read the schema catalog before writing any query; use only │
  │    labels and fields that exist.                              │
  │ 3. Docs: https://docs.rushdb.com/                             │
  └───────────────────────────────────────────────────────────────┘

  Ctrl+C to stop                            Resist the entropy. (c)
```

With a token other than `local-token`, the welcome shows `Token  set` and the
prompt refers to `$RUSHDB_TOKEN`; the token itself is never printed. When
output is not a terminal, the welcome is plain text without the logo or the
box. `--quiet` prints one line instead. `rushdb serve` prints the logo and
the address lines once it listens, without the next steps or the prompt.

The server listens on `127.0.0.1:3000` with the default settings. Check it:

```bash
rushdb health
```

## Configuring a node started with `rushdb up`

Pass any server option as a flag or its `RUSHDB_*` environment variable:

```bash
RUSHDB_TOKEN="$(openssl rand -hex 32)" \
rushdb up --data-dir ~/rushdb-data --languages sql,cypher --bolt-port 7687
```

**`config.yml`.** On first start the server writes `config.yml` into the data
directory. It is the source of truth for that directory afterwards: a flag
that disagrees with it is rejected. To change a stored setting, stop the
server, edit the file, and start it again:

```yaml
languages:
  sql: true
  gql: false
  cypher: true
  gremlin: false
  sql-pgq: false
  mongodb: false
```

> **Warning:** The default bootstrap token is `local-token`. Set `RUSHDB_TOKEN`
> to a secret value before you expose the node to anything other than your own
> machine. Secrets are never written to `config.yml`.

For production deployments, run `rushdb serve` under a service manager. All of
its flags are listed in the [CLI reference](../reference/cli-reference.md);
`rushdb serve --print-config` shows the effective `config.yml` without
starting a server.

## See also

- [Quickstart](../getting-started/quickstart.md)
- [Installation](../getting-started/installation.md)
- [CLI reference](../reference/cli-reference.md)
- [Configuration](../operations/configuration.md)
