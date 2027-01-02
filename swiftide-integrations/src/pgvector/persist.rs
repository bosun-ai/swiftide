//! Storage persistence implementation for vector embeddings.
//!
//! Implements the [`Persist`] trait for [`PgVector`], providing vector storage capabilities:
//! - Database schema initialization and setup
//! - Single-node storage operations
//! - Optimized batch storage with configurable batch sizes
//!
//! NOTE: Persisting and retrieving metadata is not supported at the moment.
//!
//! The implementation ensures thread-safe concurrent access and handles
//! connection management automatically.
use crate::pgvector::PgVector;
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use sqlx::AssertSqlSafe;
use std::sync::Arc;
use swiftide_core::{
    Persist,
    indexing::{IndexingStream, TextNode},
};

#[async_trait]
impl Persist for PgVector {
    type Input = String;
    type Output = String;
    #[tracing::instrument(skip_all)]
    async fn setup(&self) -> Result<()> {
        // Get or initialize the connection pool
        let pool = self.pool_get_or_initialize().await?;

        if self.sql_stmt_bulk_insert.get().is_none() {
            let sql = self.generate_unnest_upsert_sql()?;

            self.sql_stmt_bulk_insert
                .set(Arc::new(sql))
                .map_err(|_| anyhow!("SQL bulk store statement is already set"))?;
        }

        let mut tx = pool.begin().await?;

        // Create extension
        let sql = "CREATE EXTENSION IF NOT EXISTS vector";
        sqlx::query(sql).execute(&mut *tx).await?;

        // Create table
        let create_table_sql = self.generate_create_table_sql()?;
        sqlx::query(AssertSqlSafe(create_table_sql))
            .execute(&mut *tx)
            .await?;

        // Create HNSW index
        let index_sql = self.create_index_sql()?;
        sqlx::query(AssertSqlSafe(index_sql))
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;

        Ok(())
    }

    #[tracing::instrument(skip_all)]
    async fn store(&self, node: TextNode) -> Result<TextNode> {
        let mut nodes = vec![node; 1];
        self.store_nodes(&nodes).await?;

        let node = nodes.swap_remove(0);

        Ok(node)
    }

    #[tracing::instrument(skip_all)]
    async fn batch_store(&self, nodes: Vec<TextNode>) -> IndexingStream<String> {
        self.store_nodes(&nodes).await.map(|()| nodes).into()
    }

    fn batch_size(&self) -> Option<usize> {
        Some(self.batch_size)
    }
}

#[cfg(test)]
mod tests {
    use crate::pgvector::fixtures::{PgVectorTestData, TestContext};
    use futures_util::TryStreamExt as _;
    use std::collections::HashSet;
    use swiftide_core::{
        Persist,
        indexing::{EmbedMode, EmbeddedField},
    };

    #[test_log::test(tokio::test)]
    async fn test_persist_setup_no_error_when_table_exists() {
        let test_context = TestContext::setup_with_cfg(
            vec!["filter"].into(),
            HashSet::from([EmbeddedField::Combined]),
        )
        .await
        .expect("Test setup failed");

        test_context
            .pgv_storage
            .setup()
            .await
            .expect("PgVector setup should not fail when the table already exists");
    }

    #[test_log::test(tokio::test)]
    async fn test_batch_store_with_repeated_chunks() {
        let test_context =
            TestContext::setup_with_cfg(None, HashSet::from([EmbeddedField::Combined]))
                .await
                .expect("Test setup failed");

        let nodes = ["repeated", "other", "repeated"]
            .map(|chunk| {
                PgVectorTestData {
                    embed_mode: EmbedMode::SingleWithMetadata,
                    chunk,
                    metadata: None,
                    vectors: vec![PgVectorTestData::create_test_vector(
                        EmbeddedField::Combined,
                        1.0,
                    )],
                    expected_in_results: true,
                }
                .to_node()
            })
            .to_vec();

        let stored = test_context
            .pgv_storage
            .batch_store(nodes)
            .await
            .try_collect::<Vec<_>>()
            .await
            .expect("Repeated chunks should not fail the batch");
        assert_eq!(stored.len(), 3);

        let pool = test_context.pgv_storage.get_pool().await.unwrap();
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM swiftide_pgvector_test")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(rows, 2);
    }
}
