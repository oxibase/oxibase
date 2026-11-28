// Copyright 2026 Oxibase Contributors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Ring Buffer Table implementation for telemetry
//!
//! Provides a non-MVCC, fixed-capacity, memory-bounded table for internal logs,
//! metrics, and traces that bypasses the WAL.

use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use crate::core::{DataType, Error, Result, Row, Schema, Value};
use crate::storage::expression::Expression;
use crate::storage::traits::{QueryResult, Scanner, Table};

/// Shared storage behind a telemetry ring buffer table.
///
/// The engine keeps one of these per telemetry table and hands a fresh
/// `SystemRingBufferTable` wrapper to each transaction, so anything that must
/// survive across wrappers (rows and the auto-increment counter) lives here.
pub struct RingBuffer {
    rows: RwLock<VecDeque<Row>>,
    next_id: AtomicI64,
}

impl RingBuffer {
    /// Creates an empty ring buffer able to hold `capacity` rows before reallocating.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            rows: RwLock::new(VecDeque::with_capacity(capacity)),
            next_id: AtomicI64::new(1),
        }
    }

    fn allocate_id(&self) -> i64 {
        self.next_id.fetch_add(1, Ordering::SeqCst)
    }

    fn observe_explicit_id(&self, pk_val: i64) {
        let mut current = self.next_id.load(Ordering::SeqCst);
        while pk_val >= current {
            match self.next_id.compare_exchange_weak(
                current,
                pk_val + 1,
                Ordering::SeqCst,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }
}

impl Default for RingBuffer {
    fn default() -> Self {
        Self::with_capacity(0)
    }
}

/// A memory-bounded ring buffer table intended for telemetry data.
/// It bypasses MVCC and the WAL.
pub struct SystemRingBufferTable {
    name: String,
    schema: Schema,
    capacity: usize,
    buffer: Arc<RingBuffer>,
}

impl SystemRingBufferTable {
    /// Creates a new SystemRingBufferTable
    pub fn new(
        name: impl Into<String>,
        schema: Schema,
        capacity: usize,
        buffer: Arc<RingBuffer>,
    ) -> Self {
        Self {
            name: name.into(),
            schema,
            capacity,
            buffer,
        }
    }

    fn auto_increment_pk_index(&self) -> Option<usize> {
        self.schema
            .columns
            .iter()
            .position(|c| c.primary_key && c.auto_increment)
    }

    fn fill_auto_increment(&self, pk_idx: usize, row: &mut Row) {
        if let Some(value) = row.get(pk_idx) {
            if value.is_null() {
                let next_id = self.buffer.allocate_id();
                let _ = row.set(pk_idx, Value::Integer(next_id));
            } else if let Some(pk_val) = value.as_int64() {
                self.buffer.observe_explicit_id(pk_val);
            }
        }
    }
}

impl Table for SystemRingBufferTable {
    fn name(&self) -> &str {
        &self.name
    }

    fn schema(&self) -> &Schema {
        &self.schema
    }

    fn create_column(
        &mut self,
        _name: &str,
        _column_type: DataType,
        _nullable: bool,
    ) -> Result<()> {
        Err(Error::NotSupportedMessage(
            "Schema changes are not supported on system ring buffer tables".to_string(),
        ))
    }

    fn drop_column(&mut self, _name: &str) -> Result<()> {
        Err(Error::NotSupportedMessage(
            "Schema changes are not supported on system ring buffer tables".to_string(),
        ))
    }

    fn insert(&mut self, mut row: Row) -> Result<Row> {
        if let Some(pk_idx) = self.auto_increment_pk_index() {
            self.fill_auto_increment(pk_idx, &mut row);
        }

        let mut buf = self.buffer.rows.write();
        if buf.len() >= self.capacity {
            buf.pop_front();
        }
        buf.push_back(row.clone());
        Ok(row)
    }

    fn insert_batch(&mut self, mut rows: Vec<Row>) -> Result<()> {
        if let Some(pk_idx) = self.auto_increment_pk_index() {
            for row in &mut rows {
                self.fill_auto_increment(pk_idx, row);
            }
        }

        let mut buf = self.buffer.rows.write();
        for row in rows {
            if buf.len() >= self.capacity {
                buf.pop_front();
            }
            buf.push_back(row);
        }
        Ok(())
    }

    fn update(
        &mut self,
        _where_expr: Option<&dyn Expression>,
        _setter: &mut dyn FnMut(Row) -> Result<(Row, bool)>,
    ) -> Result<i32> {
        Err(Error::NotSupportedMessage(
            "Updates are not supported on system ring buffer tables".to_string(),
        ))
    }

    fn delete(&mut self, _where_expr: Option<&dyn Expression>) -> Result<i32> {
        Err(Error::NotSupportedMessage(
            "Deletes are not supported on system ring buffer tables".to_string(),
        ))
    }

    fn collect_rows_with_limit(
        &self,
        where_expr: Option<&dyn Expression>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Row>> {
        let buf = self.buffer.rows.read();
        let rows = if let Some(expr) = where_expr {
            buf.iter()
                .filter(|row| matches!(expr.evaluate(row), Ok(true)))
                .skip(offset)
                .take(limit)
                .cloned()
                .collect()
        } else {
            buf.iter().skip(offset).take(limit).cloned().collect()
        };
        Ok(rows)
    }

    fn collect_rows_with_limit_unordered(
        &self,
        where_expr: Option<&dyn Expression>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Row>> {
        self.collect_rows_with_limit(where_expr, limit, offset)
    }

    fn collect_all_rows(&self, where_expr: Option<&dyn Expression>) -> Result<Vec<Row>> {
        let buf = self.buffer.rows.read();
        let rows = if let Some(expr) = where_expr {
            buf.iter()
                .filter(|row| matches!(expr.evaluate(row), Ok(true)))
                .cloned()
                .collect()
        } else {
            buf.iter().cloned().collect()
        };
        Ok(rows)
    }

    fn scan(
        &self,
        column_indices: &[usize],
        where_expr: Option<&dyn Expression>,
    ) -> Result<Box<dyn Scanner>> {
        let rows = self.collect_all_rows(where_expr)?;

        let projected_rows: Vec<(i64, Row)> = rows
            .into_iter()
            .enumerate()
            .map(|(i, row)| {
                let values: Vec<Value> = column_indices
                    .iter()
                    .map(|&idx| row.get(idx).cloned().unwrap_or(Value::null_unknown()))
                    .collect();
                (i as i64, Row::from_values(values))
            })
            .collect();

        Ok(Box::new(
            crate::storage::mvcc::scanner::MVCCScanner::from_rows(
                projected_rows,
                self.schema.clone(),
                column_indices.to_vec(),
            ),
        ))
    }

    fn row_count(&self) -> usize {
        self.buffer.rows.read().len()
    }

    fn close(&mut self) -> Result<()> {
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        Ok(())
    }

    fn rollback(&mut self) {}

    fn rollback_to_timestamp(&self, _timestamp: i64) {}

    fn has_local_changes(&self) -> bool {
        false
    }

    fn get_pending_versions(&self) -> Vec<(i64, Row, bool, i64)> {
        Vec::new()
    }

    fn create_index(&self, _name: &str, _columns: &[&str], _is_unique: bool) -> Result<()> {
        Err(Error::NotSupportedMessage(
            "Indexes are not supported on system ring buffer tables".to_string(),
        ))
    }

    fn drop_index(&self, _name: &str) -> Result<()> {
        Err(Error::NotSupportedMessage(
            "Indexes are not supported on system ring buffer tables".to_string(),
        ))
    }

    fn create_btree_index(
        &self,
        _column_name: &str,
        _is_unique: bool,
        _custom_name: Option<&str>,
    ) -> Result<()> {
        Err(Error::NotSupportedMessage(
            "Indexes are not supported on system ring buffer tables".to_string(),
        ))
    }

    fn drop_btree_index(&self, _column_name: &str) -> Result<()> {
        Err(Error::NotSupportedMessage(
            "Indexes are not supported on system ring buffer tables".to_string(),
        ))
    }

    fn rename_column(&self, _old_name: &str, _new_name: &str) -> Result<()> {
        Err(Error::NotSupportedMessage(
            "Schema changes are not supported on system ring buffer tables".to_string(),
        ))
    }

    fn modify_column(
        &self,
        _name: &str,
        _column_type: DataType,
        _nullable: bool,
        _auto_increment: Option<bool>,
        _check_expr: Option<Option<String>>,
    ) -> Result<()> {
        Err(Error::NotSupportedMessage(
            "Schema changes are not supported on system ring buffer tables".to_string(),
        ))
    }

    fn select(
        &self,
        _columns: &[&str],
        _expr: Option<&dyn Expression>,
    ) -> Result<Box<dyn QueryResult>> {
        Err(Error::NotSupportedMessage(
            "select not implemented for SystemRingBufferTable yet".to_string(),
        ))
    }

    fn select_with_aliases(
        &self,
        _columns: &[&str],
        _expr: Option<&dyn Expression>,
        _aliases: &FxHashMap<String, String>,
    ) -> Result<Box<dyn QueryResult>> {
        Err(Error::NotSupportedMessage(
            "select_with_aliases not implemented for SystemRingBufferTable yet".to_string(),
        ))
    }

    fn select_as_of(
        &self,
        _columns: &[&str],
        _expr: Option<&dyn Expression>,
        _temporal_type: &str,
        _temporal_value: i64,
    ) -> Result<Box<dyn QueryResult>> {
        Err(Error::NotSupportedMessage(
            "Time travel is not supported on system ring buffer tables".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::SchemaColumn;

    fn schema() -> Schema {
        Schema::new(
            "logs",
            vec![
                SchemaColumn::with_constraints(
                    0,
                    "id",
                    DataType::Integer,
                    false,
                    true,
                    true,
                    None,
                    None,
                ),
                SchemaColumn::simple(1, "message", DataType::Text),
            ],
        )
    }

    fn id_of(row: &Row) -> i64 {
        row.get(0).and_then(|v| v.as_int64()).unwrap_or(-1)
    }

    fn new_row(msg: &str) -> Row {
        vec![Value::null_unknown(), Value::Text(msg.into())].into()
    }

    #[test]
    fn auto_increment_is_shared_across_table_handles() {
        let buffer = Arc::new(RingBuffer::with_capacity(16));

        let mut first = SystemRingBufferTable::new("logs", schema(), 16, Arc::clone(&buffer));
        let a = first.insert(new_row("a")).unwrap();

        let mut second = SystemRingBufferTable::new("logs", schema(), 16, Arc::clone(&buffer));
        let b = second.insert(new_row("b")).unwrap();
        second
            .insert_batch(vec![new_row("c"), new_row("d")])
            .unwrap();

        assert_eq!(id_of(&a), 1);
        assert_eq!(id_of(&b), 2);
        let ids: Vec<i64> = buffer.rows.read().iter().map(id_of).collect();
        assert_eq!(ids, vec![1, 2, 3, 4]);
    }

    #[test]
    fn explicit_id_advances_counter() {
        let buffer = Arc::new(RingBuffer::with_capacity(16));
        let mut table = SystemRingBufferTable::new("logs", schema(), 16, Arc::clone(&buffer));

        table
            .insert(vec![Value::Integer(10), Value::Text("x".into())].into())
            .unwrap();
        let next = table.insert(new_row("y")).unwrap();

        assert_eq!(id_of(&next), 11);
    }

    #[test]
    fn capacity_evicts_oldest_rows() {
        let buffer = Arc::new(RingBuffer::with_capacity(2));
        let mut table = SystemRingBufferTable::new("logs", schema(), 2, Arc::clone(&buffer));

        table.insert(new_row("a")).unwrap();
        table.insert(new_row("b")).unwrap();
        table.insert(new_row("c")).unwrap();

        let ids: Vec<i64> = buffer.rows.read().iter().map(id_of).collect();
        assert_eq!(ids, vec![2, 3]);
    }
}
