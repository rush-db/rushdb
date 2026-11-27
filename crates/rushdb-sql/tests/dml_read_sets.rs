//! A DML statement conflicts only with later commits that wrote what it read
//! (3.0.16): unrelated writes no longer refuse it, rows and ranges it read
//! still do (phantoms included), and reads that are not described as keys
//! fall back to every key of the tenant.

use std::sync::Arc;

use rushdb_lmpg::{FieldChange, Lmpg};
use rushdb_sql::{
    execute_sql, execute_sql_mutation, execute_sql_mutation_in_view_with_budget, SqlError,
    SqlMutationResult,
};
use rushdb_storage::{ReadView, Store};
use rushdb_types::ids::TenantId;
use serde_json::json;

fn on_backends(test: impl Fn(&Lmpg)) {
    let path = rushdb_storage::TempPath::store("sql-read-sets");
    for persistent in [false, true] {
        let store = if persistent {
            Store::open(&path).unwrap()
        } else {
            Store::new_in_memory()
        };
        test(&Lmpg::new(Arc::new(store), TenantId::from_ordinal(71)));
    }
    rushdb_storage::remove_store(&path).unwrap();
}

fn person(graph: &Lmpg, name: &str, age: i64) {
    graph
        .create_record(
            "Person",
            None,
            vec![
                ("name".into(), FieldChange::Set(json!(name))),
                ("age".into(), FieldChange::Set(json!(age))),
            ],
        )
        .unwrap();
}

fn company(graph: &Lmpg, name: &str) {
    graph
        .create_record(
            "Company",
            None,
            vec![("name".into(), FieldChange::Set(json!(name)))],
        )
        .unwrap();
}

/// A record of `label` holding `fields`, so the label is a table DML can
/// target.
fn seed_record(graph: &Lmpg, label: &str, fields: &[(&str, serde_json::Value)]) {
    graph
        .create_record(
            label,
            None,
            fields
                .iter()
                .map(|(name, value)| ((*name).to_owned(), FieldChange::Set(value.clone())))
                .collect(),
        )
        .unwrap();
}

fn pinned(graph: &Lmpg) -> Arc<ReadView> {
    Arc::new(graph.store.read_view().unwrap())
}

fn at(graph: &Lmpg, view: &Arc<ReadView>, sql: &str) -> Result<SqlMutationResult, SqlError> {
    execute_sql_mutation_in_view_with_budget(graph, Arc::clone(view), sql, None, None, None)
}

fn conflicted(result: &Result<SqlMutationResult, SqlError>) -> bool {
    matches!(result, Err(SqlError::WriteConflict(_)))
}

#[test]
fn a_write_to_another_label_does_not_refuse_a_statement() {
    on_backends(|graph| {
        person(graph, "ada", 36);
        company(graph, "acme");
        let view = pinned(graph);
        // Another label gains a record and another one changes: neither is
        // anything the statement reads.
        company(graph, "initech");
        execute_sql_mutation(
            graph,
            "UPDATE company SET name = 'acme 2' WHERE name = 'acme'",
            None,
        )
        .unwrap();
        let done = at(
            graph,
            &view,
            "UPDATE person SET age = 37 WHERE name = 'ada'",
        )
        .unwrap();
        assert_eq!(done.affected, 1);
        let rows = execute_sql(graph, "SELECT age FROM person WHERE name = 'ada'").unwrap();
        assert_eq!(rows[0]["age"], json!(37));
    });
}

#[test]
fn a_later_write_to_a_row_the_statement_read_refuses_it() {
    on_backends(|graph| {
        person(graph, "ada", 36);
        let view = pinned(graph);
        execute_sql_mutation(graph, "UPDATE person SET age = 40 WHERE name = 'ada'", None).unwrap();
        // Read `age` at 36 and would write 37 over the 40: a lost update.
        let stale = at(
            graph,
            &view,
            "UPDATE person SET age = age + 1 WHERE name = 'ada'",
        );
        assert!(conflicted(&stale), "{stale:?}");
        let rows = execute_sql(graph, "SELECT age FROM person WHERE name = 'ada'").unwrap();
        assert_eq!(rows[0]["age"], json!(40));
    });
}

#[test]
fn a_row_inserted_into_the_predicate_after_the_snapshot_refuses_it() {
    on_backends(|graph| {
        person(graph, "ada", 36);
        let view = pinned(graph);
        // A phantom: the statement at its snapshot did not see this row, so
        // committing would leave a matching row unchanged.
        person(graph, "bob", 50);
        let stale = at(graph, &view, "UPDATE person SET age = 0 WHERE age > 30");
        assert!(conflicted(&stale), "{stale:?}");
    });
}

#[test]
fn a_row_deleted_from_the_predicate_after_the_snapshot_refuses_it() {
    on_backends(|graph| {
        person(graph, "ada", 36);
        person(graph, "bob", 50);
        let view = pinned(graph);
        execute_sql_mutation(graph, "DELETE FROM person WHERE name = 'bob'", None).unwrap();
        let stale = at(graph, &view, "UPDATE person SET age = 0 WHERE age > 30");
        assert!(conflicted(&stale), "{stale:?}");
    });
}

#[test]
fn a_count_read_by_the_statement_is_a_dependency() {
    on_backends(|graph| {
        person(graph, "ada", 36);
        seed_record(graph, "Tally", &[("people", json!(0))]);
        let view = pinned(graph);
        // The label's count is read while planning; a recording view must
        // read the rows instead, so a new row conflicts.
        person(graph, "bob", 50);
        let stale = at(
            graph,
            &view,
            "INSERT INTO tally (people) SELECT count(*) FROM person",
        );
        assert!(conflicted(&stale), "{stale:?}");
    });
}

#[test]
fn a_catalog_table_read_falls_back_to_the_whole_tenant() {
    on_backends(|graph| {
        person(graph, "ada", 36);
        seed_record(graph, "Listing", &[("name", json!(""))]);
        let view = pinned(graph);
        // pg_catalog is built while planning; nothing narrower than the
        // tenant describes what it read, so any later write conflicts.
        company(graph, "acme");
        let stale = at(
            graph,
            &view,
            "INSERT INTO listing (name) SELECT relname FROM pg_catalog.pg_class",
        );
        assert!(conflicted(&stale), "{stale:?}");
    });
}

#[test]
fn an_insert_of_values_reads_nothing_and_commits_beside_any_write() {
    on_backends(|graph| {
        person(graph, "ada", 36);
        let view = pinned(graph);
        person(graph, "bob", 50);
        let done = at(
            graph,
            &view,
            "INSERT INTO person (name, age) VALUES ('cy', 20)",
        )
        .unwrap();
        assert_eq!(done.affected, 1);
        let rows = execute_sql(graph, "SELECT count(*) AS n FROM person").unwrap();
        assert_eq!(rows[0]["n"], json!(3));
    });
}

/// A small deterministic generator, so a failing case can be replayed from
/// its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const ACCOUNTS: i64 = 4;

/// One statement and what it does to the balances when it runs alone.
enum Statement {
    /// Move 10 from `from` to `to`, in one statement.
    Transfer { from: i64, to: i64 },
    /// Add 1 to every balance under `below` (a predicate read).
    Interest { below: i64 },
    /// Set `account`'s balance to the sum of all balances divided by the
    /// number of accounts (reads every row).
    Level { account: i64 },
}

impl Statement {
    fn random(rng: &mut Rng) -> Self {
        let a = i64::try_from(rng.below(4)).unwrap();
        match rng.below(3) {
            0 => {
                let to = (a + 1 + i64::try_from(rng.below(3)).unwrap()) % ACCOUNTS;
                Self::Transfer { from: a, to }
            }
            1 => Self::Interest {
                below: 90 + i64::try_from(rng.below(30)).unwrap(),
            },
            _ => Self::Level { account: a },
        }
    }

    fn sql(&self) -> String {
        match self {
            Self::Transfer { from, to } => format!(
                "UPDATE account SET bal = CASE WHEN n = {from} THEN bal - 10 ELSE bal + 10 END \
                 WHERE n IN ({from}, {to})"
            ),
            Self::Interest { below } => {
                format!("UPDATE account SET bal = bal + 1 WHERE bal < {below}")
            }
            Self::Level { account } => format!(
                "UPDATE account SET bal = (SELECT sum(bal) FROM account) / {ACCOUNTS} \
                 WHERE n = {account}"
            ),
        }
    }

    fn apply(&self, balances: &mut [i64]) {
        match self {
            Self::Transfer { from, to } => {
                balances[usize::try_from(*from).unwrap()] -= 10;
                balances[usize::try_from(*to).unwrap()] += 10;
            }
            Self::Interest { below } => {
                for balance in balances.iter_mut().filter(|b| **b < *below) {
                    *balance += 1;
                }
            }
            Self::Level { account } => {
                let sum: i64 = balances.iter().sum();
                balances[usize::try_from(*account).unwrap()] = sum / ACCOUNTS;
            }
        }
    }
}

fn balances(graph: &Lmpg) -> Vec<i64> {
    execute_sql(graph, "SELECT n, bal FROM account ORDER BY n")
        .unwrap()
        .iter()
        .map(|row| row["bal"].as_i64().unwrap())
        .collect()
}

/// Statements run at snapshots taken in a random interleaving; whatever
/// commits must leave the balances a serial run of the committed statements,
/// in commit order, leaves. A narrowed read set that misses a dependency
/// shows up as a mismatch (a lost update or a missed phantom).
fn serial_oracle_round(graph: &Lmpg, seed: u64) {
    let mut rng = Rng(seed | 1);
    // The label stays a table: this round's accounts are created before
    // the last round's are deleted.
    let round = seed % 1_000_000;
    for n in 0..ACCOUNTS {
        seed_record(
            graph,
            "Account",
            &[
                ("n", json!(n)),
                ("bal", json!(100)),
                ("round", json!(round)),
            ],
        );
    }
    execute_sql_mutation(
        graph,
        &format!("DELETE FROM account WHERE round <> {round}"),
        None,
    )
    .unwrap();
    let mut model = balances(graph);
    let statements: Vec<Statement> = (0..2 + rng.below(4))
        .map(|_| Statement::random(&mut rng))
        .collect();
    // Take each statement's snapshot at a random point among the others'
    // commits: pending[i] holds statement i's view until it runs.
    let mut pending: Vec<Option<Arc<ReadView>>> = statements.iter().map(|_| None).collect();
    let mut order: Vec<usize> = (0..statements.len()).collect();
    for i in (1..order.len()).rev() {
        order.swap(
            i,
            usize::try_from(rng.below(u64::try_from(i + 1).unwrap())).unwrap(),
        );
    }
    let mut log = Vec::new();
    for &i in &order {
        log.push(format!(
            "snapshot {i} at {}",
            graph.store.committed_version()
        ));
        pending[i] = Some(pinned(graph));
        // Run some statements whose snapshot is already taken.
        while rng.below(2) == 0 {
            let ready: Vec<usize> = (0..statements.len())
                .filter(|&j| pending[j].is_some())
                .collect();
            if ready.is_empty() {
                break;
            }
            let j = ready[usize::try_from(rng.below(u64::try_from(ready.len()).unwrap())).unwrap()];
            log.push(run(
                graph,
                (j, &statements[j]),
                pending[j].take().unwrap(),
                &mut model,
                seed,
            ));
        }
    }
    for j in 0..statements.len() {
        if let Some(view) = pending[j].take() {
            log.push(run(graph, (j, &statements[j]), view, &mut model, seed));
        }
    }
    assert_eq!(balances(graph), model, "seed {seed}:\n{}", log.join("\n"));
}

/// Run `statement` at `view`: a commit applies it to the model. Returns
/// what happened, for a failing seed's report.
fn run(
    graph: &Lmpg,
    (i, statement): (usize, &Statement),
    view: Arc<ReadView>,
    model: &mut [i64],
    seed: u64,
) -> String {
    let sql = statement.sql();
    let snapshot = view.commit_index();
    match execute_sql_mutation_in_view_with_budget(graph, view, &sql, None, None, None) {
        // A statement that wrote nothing (no row matched, or every new value
        // equals the old one) is read-only: it serializes at its snapshot,
        // and changes nothing in the serial run either.
        Ok(done) if done.commit_index == snapshot => {
            format!("{i} wrote nothing at {snapshot} ({sql})")
        }
        Ok(done) => {
            statement.apply(model);
            format!(
                "{i} committed at {} ({sql}) -> model {model:?}",
                done.commit_index
            )
        }
        Err(SqlError::WriteConflict(_)) => format!("{i} conflicted ({sql})"),
        Err(other) => panic!("seed {seed}: {sql}: {other:?}"),
    }
}

#[test]
fn committed_statements_match_a_serial_run_of_them_200_times() {
    let graph = Lmpg::new(Arc::new(Store::new_in_memory()), TenantId::from_ordinal(72));
    for seed in 1..=200 {
        serial_oracle_round(&graph, 0x9e37_79b9_7f4a_7c15 ^ seed);
    }
}

#[test]
fn committed_statements_match_a_serial_run_on_a_persistent_store() {
    let path = rushdb_storage::TempPath::store("sql-read-sets-oracle");
    {
        let graph = Lmpg::new(
            Arc::new(Store::open(&path).unwrap()),
            TenantId::from_ordinal(72),
        );
        for seed in 1..=40 {
            serial_oracle_round(&graph, 0x2545_f491_4f6c_dd1d ^ seed);
        }
    }
    rushdb_storage::remove_store(&path).unwrap();
}
