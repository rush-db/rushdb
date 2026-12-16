# Full-text search

This page explains RushDB's keyword search: declaring a text index on a label,
choosing between `immediate` and `eventual` consistency, writing queries, and
reading BM25 scores. It is for developers adding search boxes, keyword
filtering, or the lexical half of [hybrid search](hybrid-search.md).

A text index is a declared index (`kind: "text"`) that shares the catalog,
naming and online build lifecycle of [ordered indexes](indexes.md). Its
inverted index is maintained by a background applier from a durable queue of
changed records.

## Declare a text index

A text index covers the records of **one label** and either **one property**
or, with `property: "*"`, **every string value of the record** (including
strings inside arrays and nested objects).

### Protocol

```bash
curl -s http://127.0.0.1:3000/protocol/v1/execute \
  -H "Authorization: Bearer $RUSHDB_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "protocolVersion": 1,
    "operation": {
      "kind": "index",
      "index": {
        "kind": "create",
        "definition": {
          "name": "docs",
          "label": "Doc",
          "property": "*",
          "kind": "text",
          "consistency": "immediate"
        }
      }
    }
  }'
```

| Field | Required | Description |
|---|---|---|
| `name` | yes | Tenant-unique index name (shared namespace with ordered indexes). |
| `label` | yes | Label of the records to index. |
| `property` | yes | A property name, or `*` for every string value of the record. |
| `kind` | yes | `text`. |
| `consistency` | no | `eventual` (default) or `immediate`. Any other value is rejected. |
| `include` | no | Property names kept next to each document: see [Included columns](#included-columns). |

### Statement languages

Send these through `mutate.statement`:

| Language | Create |
|---|---|
| Cypher / GQL | `CREATE FULLTEXT INDEX name [IF NOT EXISTS] FOR (n:Label) ON EACH [n.prop] [OPTIONS {indexConfig: {consistency: 'immediate'}}]` |
| SQL | `CREATE INDEX name ON Label(prop) USING TEXT [IMMEDIATE] [INCLUDE (col, …)]` |
| Mongo | `{"createIndex": {"collection": "Label", "property": "prop", "kind": "text", "name": "…", "consistency": "immediate", "include": ["col", …]}}` |

```json
{
  "protocolVersion": 1,
  "operation": {
    "kind": "mutate",
    "mutation": {
      "kind": "statement",
      "language": "cypher",
      "statement": "CREATE FULLTEXT INDEX titles FOR (d:Doc) ON EACH [d.title] OPTIONS {indexConfig: {consistency: 'immediate'}}"
    }
  }
}
```

A text index covers exactly one property or `*`; `ON EACH [d.title, d.body]`
is rejected. To search several properties, declare an index with `*`, or one
index per property and run [hybrid](hybrid-search.md) or separate queries.
Text indexes are listed by `describe.indexes` and `SHOW INDEXES`, and dropped
with `index.drop` / `DROP INDEX` (see [Indexes](indexes.md)).

### Included columns

A text index can keep a few other properties of each record next to its
document, so that a search can filter, count, group and order by them
without reading the records:

```sql
CREATE INDEX log_body ON Log(body) USING TEXT INCLUDE (service, severity, ts);
```

- **What they answer:** a SQL `text_search` joined to the label on `__id`
  is answered from the index alone when every label column it filters,
  counts, groups or orders by is included:
  - filters `=`, `IN`, and `<`, `<=`, `>`, `>=`, `BETWEEN` on numbers and
    datetimes (text: `=` and `IN`);
  - `count(*)`, alone or `GROUP BY` included columns and
    `date_trunc('second' | 'minute' | 'hour' | 'day', <datetime>)`;
  - `ORDER BY <number or datetime column> LIMIT k` with a filter on that
    column (only the `k` records returned are read, and the hits' `score`
    is not selected).

  The search's limit must keep every match (as `text_search(..., 1000000000)`
  does). The index answers only when it holds exactly the records of the
  statement's snapshot. With a change still pending, or applied after the
  statement began, the statement reads the records as usual, with the same
  result.
- **Which:** up to 16 properties of the label, named when the index is
  declared. Each must hold **one type** of single value on the label's
  records: text, integer, float, boolean, datetime or date. A property with
  several types, an array, or no value on any record of the label is
  refused, and the error names it. `describe.indexes` lists each included
  column with its type.
- **Kept in step:** a column's value is written with the document, from the
  same record, every time the record changes or is deleted. It lags the
  record exactly as the text does (`eventual` or `immediate`).
- **Missing values:** a record without the property, or holding a value of
  another type than the column's, has no value in that column.
- **Changing the list:** drop the index and declare it again (it rebuilds
  from the records). Renaming an included property is refused while the
  index exists. A text index declared without `include` is unchanged.
- **Cost:** each column takes a few bytes per document (text is
  dictionary-coded; numbers and dates are bit-packed) in the index's files.
- **Replicated deployments:** upgrade every follower to 3.0.21 or later
  first. Until each registered follower reports it, the leader refuses to
  declare an index with included columns and names the followers still on
  an earlier release (see [Replication](../operations/replication.md#requirements)).
  The leader checks only followers that hold a replication claim, so
  upgrade every follower first, including stopped and new ones.
  A store where such an index was declared cannot be moved back to a release
  before 3.0.21.

## Lifecycle and consistency

The new index starts in `building`. The builder walks the label's records in
batches and queues each one for the applier; when it reaches `ready`, searches
are accepted. Searching an index that is not ready fails with
``text index `<name>` is building`` (or `dropping`).

After that, every commit that creates, changes, relabels or deletes a covered
record queues the record in the same commit. The applier re-reads the
record's current text, replaces its document in the inverted index, and then
removes the queue entries it consumed. A change committed after the applier
took its snapshot stays queued, so no update is lost.

| `consistency` | When a search sees a committed write | Cost |
|---|---|---|
| `eventual` (default) | After the background applier processes it: each write wakes the applier, so a small write is searchable within milliseconds (otherwise it runs every 250 ms). A search sent at the same moment can still miss it and says so in `pending`. | Writes and searches never wait for indexing. |
| `immediate` | Always: a search first applies every queued change up to its snapshot (read-your-writes). | The first search after a burst of writes pays for indexing them. |

> **Note:** An `immediate` search applies at most 32,768 queued changes
> before it runs. After an extremely large write burst, a search may run
> before the rest are applied; they are applied by later searches and by the
> background applier.

`/metrics` exposes the backlog of every text index as the
`rushdb_text_pending{index="…"}` gauge (see
[Metrics](../reference/metrics.md)). In multitenant mode the gauge sums
indexes of the same name over the resident tenants. Each search also
reports its index's backlog as `pending`. Text indexes never hold back WAL
retention, and an index with nothing queued never commits.

### Reading your own writes

An `eventual` index never makes a write or a search wait, so a search sent
right after a write may not see it yet. A client that needs its own writes
in the results has two options:

- declare the index `immediate`, so every search first applies what is
  queued; or
- keep it `eventual` and repeat the search while the response reports
  `pending` greater than `0`.

The same holds for an index created over existing records: once
`describe indexes` reports it `ready`, its records are queued for the
applier, and a search reports them in `pending` until they are applied.

## Search

`query.text` returns the top BM25 matches of one text index.

| Field | Type | Required | Default | Description |
|---|---|---|---|---|
| `index` | string | yes | — | Text index name. |
| `query` | string | yes | — | The text to search for, as words: every character is text (see [Query syntax](#query-syntax) for the opt-in operator syntax). An empty or blank query returns no hits. |
| `limit` | integer | no | 10 | Maximum hits. `0` returns no hits. |
| `allTerms` | boolean | no | `false` | Every term must match (AND) instead of any (OR). Under `syntax: "query"`, explicit `OR`, `+` and `-` still apply. |
| `phrase` | boolean | no | `false` | Match the whole query as one phrase: the terms adjacent and in order. |
| `syntax` | string | no | `"terms"` | `"terms"`: the query is words. `"query"`: the [query syntax](#query-syntax) below. |

```bash
curl -s http://127.0.0.1:3000/protocol/v1/execute \
  -H "Authorization: Bearer $RUSHDB_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "protocolVersion": 1,
    "operation": {
      "kind": "query",
      "query": { "kind": "text", "index": "docs", "query": "quick fox", "limit": 10 }
    }
  }'
```

```json
{
  "protocolVersion": 1,
  "response": {
    "kind": "textHits",
    "total": 1,
    "pending": 0,
    "rows": [
      { "id": "0192f0c4-7a1e-7b8a-9c3d-2f6e5a4b3c21", "score": 0.5753642 }
    ]
  }
}
```

Each row holds the record `id` and its `score`; `total` is the number of rows
returned. `pending` is the number of changes not yet applied to the index
when the search ran: an `eventual` index may miss up to that many recent
writes (an `immediate` index reports `0` unless a write burst exceeded its
apply bound). Fetch the records themselves with `query.records` and an `$id`
filter, or use [hybrid search](hybrid-search.md), which returns full records
and can apply a `predicate`.

> **Note:** `query.text` takes no `labels` or `predicate` and no `offset`.
> To filter or page lexical results, use `query.hybrid` with only a `text`
> leg.

`query.text` is unavailable when a data-access policy is enforced on the
tenant; `query.hybrid` remains available and applies the policy to every
returned record.

### From statement languages

Every statement language searches the same text indexes. A statement sees
the index as applied when it runs (an `immediate` index first applies its
pending changes); what the statement itself writes is not searchable until it
commits. Under an enforced data-access policy, statements are refused, as
for every statement.

| Language | Search | Example |
|---|---|---|
| SQL | `text_search(index, query [, limit [, options]])`, a table of `(id, score)` | `SELECT d.title, t.score FROM text_search('docs', 'quick fox', 20) AS t JOIN doc d ON d.__id = t.id ORDER BY t.score DESC` |
| Cypher, GQL | `text_match(n.prop, 'query')` (boolean) and `text_score(n.prop, 'query')` (BM25 score) | `MATCH (d:Doc) WHERE text_match(d.title, 'fox') RETURN d.title ORDER BY text_score(d.title, 'fox') DESC LIMIT 10` |
| Mongo | `{"$text": {"$search": "..."}}` in a `find` filter or the first `$match`; `{"$meta": "textScore"}` in `projection`/`sort` | `{"collection": "Doc", "filter": {"$text": {"$search": "fox"}}, "sort": {"score": {"$meta": "textScore"}}}` |

- **SQL:** `limit` defaults to 10; `options` is JSON text,
  `'{"allTerms": true}'` or `'{"phrase": true}'`. Arguments must be literals.
  A bad call (unknown index, wrong arguments, unparsable query) fails with
  `invalid_request`.
- **Cypher, GQL:** the property names the index: `text_match(d.title, …)`
  uses the `ready` text index on `title` of the record's label, and
  ``d.`*` `` the index over every string. `ORDER BY text_score(…) DESC LIMIT k`
  reads only the top `k` from the index. A property with no ready text index,
  or an unparsable query, fails with `invalid_request`.
- **Mongo:** the collection's one text index answers `$text` (MongoDB allows
  one per collection; a label with several is refused, as is one with none).
  The rest of the filter, `skip`, `limit` and `$group` apply to the matches.
  `$caseSensitive` and `$diacriticSensitive` must be `false` (analysis is
  fixed), `$language` is ignored, and sorting a pipeline by `textScore` is
  refused.

### Text analysis

Analysis is fixed; there are no configurable analyzers.

| Step | Behaviour |
|---|---|
| Tokenization | Text is split on every character that is not a letter or digit. |
| Long tokens | Tokens longer than 40 bytes are dropped. |
| Case | Tokens are lower-cased; search is case-insensitive. |
| Stemming, stop words | None. `running` does not match `run`; `the` is indexed. |
| Values | Only string values are indexed. With `*`, every string in the record (including array elements and nested objects) is joined into one document. |

The query string goes through the same analysis.

### Query syntax

By default (`syntax: "terms"`) the query is plain words: it goes through the
same analysis as the documents, and every character is text, so
`chemokines: role`, `virus' genome` and `AND OR NOT` are searched as the
words they contain. `syntax: "query"` opts into the operator syntax below.
SQL's `text_search`, Cypher's and GQL's `text_match`/`text_score` and Mongo's
`$text` always read the operator syntax.

| Syntax | Meaning | Example |
|---|---|---|
| `a b` | Any term may match (OR); records matching more terms rank higher. | `quick fox` |
| `"a b"` | Phrase: the terms must be adjacent, in order. | `"brown fox"` |
| `"a b"~N` | Proximity: the phrase's terms within `N` positions of where the phrase puts them. | `"failed order"~2` |
| `+a` | `a` must match. | `+graph database` |
| `-a` | `a` must not match. | `graph -relational` |
| `a AND b`, `a OR b`, `NOT a` | Boolean operators (upper case). | `graph AND NOT sql` |
| `( … )` | Grouping. | `(graph OR network) AND storage` |
| `a^N` | Multiply the score of `a` by `N`. | `graph^2 database` |
| `word*` | Prefix: any term starting with `word`. | `conn*` |
| `*word`, `*word*`, `wo*rd` | Wildcard: `*` stands for any run of characters, anywhere in the term. | `*tion`, `*nnec*` |
| `word~1`, `word~2` | Fuzzy: any term within that many single-character edits (insert, delete, substitute) of `word`. | `connection~1` |
| `/regex/` | Regular expression: any term the expression matches in full. | `/c.che/` |
| `"a b"*` | Phrase prefix: the phrase, its last term a prefix. | `"connection ref"*` |

`NOT` and `-` exclude in every position: `error AND NOT cache`,
`error AND (NOT cache)` and `+error -cache` return the same records with the
same scores. A query made only of exclusions (`NOT cache`, `-cache -error`)
matches every indexed record except the excluded ones.

#### Term patterns

Prefix, wildcard, fuzzy and regular-expression terms match the **terms of the
index**: lower-cased words of letters and digits (see
[Text analysis](#text-analysis)). So:

- A pattern matches within one word, never across a space or punctuation:
  `conn*` matches `connection` and `connects`, but nothing in `con-nect`,
  which is indexed as `con` and `nect`.
- Prefix, wildcard and fuzzy terms are case-insensitive (`CONN*` is
  `conn*`). A regular expression is matched as written against lower-case
  terms, so `/C.che/` matches nothing; write `/c.che/`.
- A regular expression must match the whole term: `/c.che/` matches `cache`
  but not `caches`; `/cach.*/` matches both. The syntax is the Rust `regex`
  crate's; anchors and word boundaries (`^`, `$`, `\b`) are refused, since
  the match is always the whole term. The expression compiles to an
  automaton of at most 10 MiB; a larger one is refused.
- The fuzzy distance is Levenshtein's: `connection~1` matches `connections`
  and `conection`; `connection~2` also matches `collection`. A swap of two
  adjacent letters counts as two edits. The distance is `0`, `1` or `2`.
  Only a word, `~` and one digit is fuzzy: any other `~` (`foo~`, `~user`,
  `5~10`) is text, so the analyzer splits the word there.
- Every hit of a pattern term scores the same (a constant 1, times any
  boost): records are not ranked by how often or how closely they match. In
  a query with other terms, those terms still rank the records. A query
  made only of patterns and exclusions returns its first `limit` hits as
  the index holds them, not the lowest records among the tied ones, so it
  costs one pass however many records match.

**Cost.** A pattern term walks the index's term dictionary with an automaton
and unions the postings of every term it matches into one bitmap per index
segment (one bit per indexed record). A prefix (`conn*`) reads only the
terms that start with it. A fuzzy term, or a pattern that starts with text
(`con*ion`, `/c.che/`), leaves a branch of the dictionary as soon as the
branch can no longer match. A pattern that starts with a wildcard (`*tion`,
`*nnec*`, `/.*tion/`) reads every term of the index, so its cost grows with
the number of distinct words indexed rather than with the number of matches.
None of them reads the records themselves.

#### What is refused

Under `syntax: "query"`, characters such as `:`, `^`, `*`, `~`, `/`, `[`,
`]`, `{`, `}`, `!` and `\` have special meaning; wrap terms containing them
in double quotes. A query is refused with `invalid_request` and a message
naming the problem, never answered with an empty result, when it:

- does not parse;
- names a field (`owner:1`, `body:conn*`): only the indexed text is
  searched;
- uses a term range (`[conn TO cono}`) or a set (`IN [a b]`);
- puts a pattern on anything but one word of letters and digits
  (`con-n*`), asks for a fuzzy distance above 2 (`connection~3`), or
  combines fuzzy and wildcard (`conn*~1`);
- has a regular expression that does not compile or uses an anchor.

Whatever the syntax, an unknown index is `not_found`, a name of another index
kind is `invalid_request`, and an index still building is `unavailable`
(retryable).

### Scoring

Hits are ranked by BM25 with tantivy's default parameters, using per-index
term statistics. Scores are only comparable **within one result set**; do not
compare scores across queries or indexes, and do not combine them with vector
scores directly (use [hybrid search](hybrid-search.md), which fuses ranks, not
scores). Equal scores are ordered deterministically by record; when a
`limit` cuts through hits with equal scores, the lowest records are kept,
except in a query of only patterns and exclusions (see
[Term patterns](#term-patterns)).

## Storage

Each text index keeps its inverted index in files under the data directory
(`<data-dir>/text/<tenant>/<index-id>/`); in-memory stores keep it in RAM.
These files are derived from the records and the durable change queue. They
are deleted when the index finishes dropping or the tenant is purged. A node
keeps at most 256 on-disk text indexes open and reopens an idle one from its
files when it is searched again; an in-memory store keeps every index open,
since the open index is its only copy.

## See also

- [Hybrid search](hybrid-search.md)
- [Indexes](indexes.md)
- [Text internals](../architecture/text-internals.md)
- [Metrics](../reference/metrics.md)
- [Cypher](../languages/cypher.md)
- [SQL](../languages/sql.md)
- [Mongo](../languages/mongo.md)
