//! How an operation is classified: write or read, its scheduler class, its metric labels, and the work its response reports.

use rushdb_protocol::{
    Describe, IndexOperation, Ingest, Mutation, Operation, Query, Response, TransactionOperation,
};

use crate::node::Node;

/// True for an operation a streaming-replication follower must reject
///: every write except starting or discarding a
/// transaction coordinator scope, mirroring the maintenance-mode gate's
/// own `Begin`/`Rollback` exception below.
pub(super) fn is_write(operation: &Operation) -> bool {
    match operation {
        Operation::Mutate { .. }
        | Operation::Ingest { .. }
        | Operation::Index { .. }
        | Operation::PurgeTenant => true,
        Operation::Transaction { transaction } => !matches!(
            transaction,
            TransactionOperation::Begin { .. } | TransactionOperation::Rollback { .. }
        ),
        Operation::Policy { policy } => {
            matches!(policy, rushdb_protocol::PolicyOperation::Put { .. })
        }
        Operation::Query { .. } | Operation::Describe { .. } | Operation::Backup { .. } => false,
    }
}

pub(super) fn execution_operation_class(operation: &Operation) -> rushdb_engine::OperationClass {
    match operation {
        Operation::Query { .. } | Operation::Describe { .. } => rushdb_engine::OperationClass::Read,
        Operation::Transaction { .. } => rushdb_engine::OperationClass::Transaction,
        Operation::Backup { .. } | Operation::Policy { .. } => {
            rushdb_engine::OperationClass::Maintenance
        }
        Operation::Mutate { .. }
        | Operation::Ingest { .. }
        | Operation::Index { .. }
        | Operation::PurgeTenant => rushdb_engine::OperationClass::Write,
    }
}

/// Fine-grained operation label for metrics and slow-call logging. The
/// hierarchy is `area.detail` so dashboards can aggregate by prefix; unknown
/// shapes must never appear — every variant is listed explicitly.
pub(crate) fn operation_kind(operation: &Operation) -> &'static str {
    match operation {
        Operation::Query { query } => match query {
            Query::Statement { .. } => "query.statement",
            Query::GremlinBytecode { .. } => "query.gremlinBytecode",
            Query::Records { .. } => "query.records",
            Query::ExportCsv { .. } => "query.exportCsv",
            Query::Cursor { .. } => "query.cursor",
            Query::Record { .. } => "query.record",
            Query::Relationships { .. } => "query.relationships",
            Query::PropertyValues { .. } => "query.propertyValues",
            Query::Vector { .. } => "query.vector",
            Query::JoinPairs(_) => "query.joinPairs",
            Query::VectorIndexCandidates { .. } => "query.vectorIndexCandidates",
            Query::Text { .. } => "query.text",
            Query::Hybrid { .. } => "query.hybrid",
            Query::Path { .. } => "query.path",
            Query::SearchValues { .. } => "query.searchValues",
        },
        Operation::Mutate { mutation } => match mutation {
            Mutation::Statement { .. } => "mutate.statement",
            Mutation::GremlinBytecode { .. } => "mutate.gremlinBytecode",
            Mutation::PutRecord { .. } => "mutate.putRecord",
            Mutation::DeleteRecord { .. } => "mutate.deleteRecord",
            Mutation::RetypeRecord { .. } => "mutate.retypeRecord",
            Mutation::DeleteRecords { .. } => "mutate.deleteRecords",
            Mutation::DeleteProperty { .. } => "mutate.deleteProperty",
            Mutation::RenameProperty { .. } => "mutate.renameProperty",
            Mutation::RequireProperty { .. } => "mutate.requireProperty",
            Mutation::DropRequiredProperty { .. } => "mutate.dropRequiredProperty",
            Mutation::LinkRecords { .. } => "mutate.linkRecords",
            Mutation::UnlinkRecords { .. } => "mutate.unlinkRecords",
            Mutation::RetypeRelations { .. } => "mutate.retypeRelations",
            Mutation::LinkRecordsById { .. } => "mutate.linkRecordsById",
            Mutation::LinkRecordsPairs { .. } => "mutate.linkRecordsPairs",
            Mutation::UnlinkRecordsById { .. } => "mutate.unlinkRecordsById",
            Mutation::UpdateRelationshipsById { .. } => "mutate.updateRelationshipsById",
        },
        Operation::Describe { describe } => match describe {
            Describe::Schema { .. } => "describe.schema",
            Describe::Labels { .. } => "describe.labels",
            Describe::Properties { .. } => "describe.properties",
            Describe::QueryLanguages => "describe.queryLanguages",
            Describe::Capabilities => "describe.capabilities",
            Describe::BuildInfo => "describe.buildInfo",
            Describe::Explain { .. } => "describe.explain",
            Describe::ExplainVector { .. } => "describe.explainVector",
            Describe::Indexes => "describe.indexes",
            Describe::VectorIndexes => "describe.vectorIndexes",
            Describe::VectorIndex { .. } => "describe.vectorIndex",
            Describe::Names { .. } => "describe.names",
            Describe::SchemaSummary { .. } => "describe.schemaSummary",
            Describe::ValueOverlap { .. } => "describe.valueOverlap",
        },
        Operation::Ingest { ingest } => match ingest {
            Ingest::Documents { .. } => "ingest.documents",
            Ingest::Csv { .. } => "ingest.csv",
        },
        Operation::Index { index } => match index {
            IndexOperation::Create { .. } => "index.create",
            IndexOperation::Drop { .. } => "index.drop",
            IndexOperation::CreateVector { .. } => "index.createVector",
            IndexOperation::DropVector { .. } => "index.dropVector",
            IndexOperation::UpsertVectors { .. } => "index.upsertVectors",
            IndexOperation::RevalidateVector { .. } => "index.revalidateVector",
        },
        Operation::Transaction { transaction } => match transaction {
            TransactionOperation::Begin { .. } => "transaction.begin",
            TransactionOperation::Stage { .. } => "transaction.stage",
            TransactionOperation::Commit { .. } => "transaction.commit",
            TransactionOperation::Rollback { .. } => "transaction.rollback",
        },
        Operation::PurgeTenant => "purgeTenant",
        Operation::Backup { .. } => "backup",
        Operation::Policy { policy } => match policy {
            rushdb_protocol::PolicyOperation::Get => "policy.get",
            rushdb_protocol::PolicyOperation::Put { .. } => "policy.put",
        },
    }
}

pub(super) fn operation_label(operation: &Operation) -> &'static str {
    match operation {
        Operation::Query { .. } => "query",
        Operation::Mutate { .. } => "mutate",
        Operation::Describe { .. } => "describe",
        Operation::Ingest { .. } => "ingest",
        Operation::Index { .. } => "index",
        Operation::Transaction { .. } => "transaction",
        Operation::PurgeTenant => "purge_tenant",
        Operation::Backup { .. } => "backup",
        Operation::Policy { .. } => "policy",
    }
}

pub(super) fn response_row_count(response: &Response) -> u64 {
    match response {
        Response::Records { records, .. }
        | Response::Rows { rows: records, .. }
        | Response::TextHits { rows: records, .. }
        | Response::StatementMutation { rows: records, .. }
        | Response::Ingested { records, .. } => records.len() as u64,
        Response::Relationships { relationships, .. } => relationships.len() as u64,
        Response::PropertyValues { values, .. } => values.len() as u64,
        _ => 0,
    }
}

pub(super) fn observe_response_work(
    node: &Node,
    operation: &str,
    response: &Response,
    bytes: usize,
) {
    node.observe_work(operation, "response_rows", response_row_count(response));
    node.observe_work(operation, "response_bytes", bytes as u64);
}
