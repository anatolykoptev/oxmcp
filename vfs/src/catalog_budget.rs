use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use serde_json::Value;

mod writer;

const MAX_CATALOG_BYTES: usize = 64 * 1024 * 1024;

/// Cumulative discovery and projection allowance, shared by every server in a mount.
#[derive(Clone)]
pub(crate) struct CatalogBudget {
    pool: Arc<Mutex<usize>>,
    ledger: Arc<Mutex<usize>>,
}

impl Default for CatalogBudget {
    fn default() -> Self {
        Self::with_limit(MAX_CATALOG_BYTES)
    }
}

impl CatalogBudget {
    pub(crate) fn with_limit(limit: usize) -> Self {
        Self {
            pool: Arc::new(Mutex::new(limit)),
            ledger: Arc::new(Mutex::new(0)),
        }
    }

    pub(crate) fn child(&self) -> Self {
        Self {
            pool: Arc::clone(&self.pool),
            ledger: Arc::new(Mutex::new(0)),
        }
    }

    /// A ledger of its own, whose charges go back to the pool when it drops.
    pub(crate) fn scoped(&self) -> Scoped {
        Scoped(self.child())
    }

    pub(crate) fn remaining(&self) -> usize {
        *self.pool.lock().unwrap()
    }

    pub(crate) fn charge(&self, bytes: usize) -> Result<()> {
        let mut pool = self.pool.lock().unwrap();
        *pool = pool
            .checked_sub(bytes)
            .context("catalog exceeds mount byte limit")?;
        let mut ledger = self.ledger.lock().unwrap();
        *ledger = ledger.saturating_add(bytes);
        Ok(())
    }

    /// Charge the shared pool for bytes the mount keeps whatever happens to any one
    /// server (a shared launcher image): they are never in a refundable ledger.
    pub(crate) fn charge_fixed(&self, bytes: usize) -> Result<()> {
        let mut pool = self.pool.lock().unwrap();
        *pool = pool
            .checked_sub(bytes)
            .context("catalog exceeds mount byte limit")?;
        Ok(())
    }

    pub(crate) fn charged(&self) -> usize {
        *self.ledger.lock().unwrap()
    }

    pub(crate) fn refund(&self) {
        let mut pool = self.pool.lock().unwrap();
        let mut ledger = self.ledger.lock().unwrap();
        *pool = pool.saturating_add(*ledger);
        *ledger = 0;
    }

    /// Account for the decoded entries and both retained copies of a next cursor
    /// (the pagination set and the next request) before extending either collection.
    pub(crate) fn charge_page(&self, batch: &[Value], cursor: Option<&String>) -> Result<()> {
        // Allow for growth of the aggregate entries vector as pages are appended.
        let slots = size_of_val(batch).saturating_mul(2);
        let mut bytes = batch
            .iter()
            .fold(slots, |n, v| n.saturating_add(heap_bytes(v)));
        if let Some(cursor) = cursor {
            let copy = size_of::<String>().saturating_add(cursor.capacity());
            bytes = bytes.saturating_add(copy.saturating_mul(2));
        }
        self.charge(bytes)
    }
}

/// What a catalog's owner keeps charged only while the owner lives.
pub(crate) struct Scoped(CatalogBudget);

impl std::ops::Deref for Scoped {
    type Target = CatalogBudget;

    fn deref(&self) -> &CatalogBudget {
        &self.0
    }
}

impl Drop for Scoped {
    fn drop(&mut self) {
        self.0.refund();
    }
}

/// Bytes that keep their own charge: whoever holds the bytes holds the charge, so it goes back
/// to the pool with the last holder (`Bytes::from_owner` shares one `Charged` between clones).
pub(crate) struct Charged {
    bytes: Box<[u8]>,
    _charge: Scoped,
}

impl Charged {
    pub(crate) fn new(bytes: Vec<u8>, charge: Scoped) -> Self {
        Self {
            bytes: bytes.into_boxed_slice(),
            _charge: charge,
        }
    }
}

impl AsRef<[u8]> for Charged {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

// The parent accounts for the inline Value slot. Only walk borrowed children
// of the already-decoded JSON; there is no second encoded or decoded page.
fn heap_bytes(value: &Value) -> usize {
    match value {
        Value::String(s) => s.capacity(),
        Value::Array(items) => {
            let slots = items.capacity().saturating_mul(size_of::<Value>());
            items
                .iter()
                .fold(slots, |n, v| n.saturating_add(heap_bytes(v)))
        }
        Value::Object(fields) => {
            // Allow for a sparsely occupied first map node and spare member
            // slots and links as the object grows. This is a size estimate.
            let slot = size_of::<(String, Value)>() + size_of::<usize>();
            let slots = fields
                .len()
                .saturating_mul(2)
                .saturating_add(if fields.is_empty() { 0 } else { 12 });
            fields
                .iter()
                .fold(slots.saturating_mul(slot), |n, (key, v)| {
                    n.saturating_add(key.capacity())
                        .saturating_add(heap_bytes(v))
                })
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn charges_are_shared_and_failed_reservations_preserve_the_remainder() {
        let budget = CatalogBudget::with_limit(20);
        let other = budget.clone();
        budget.charge(12).unwrap();
        assert!(other.charge(usize::MAX).is_err());
        other.charge(8).unwrap();
        assert_eq!(budget.remaining(), 0);
        assert!(budget.charge(1).is_err());
    }

    #[test]
    fn refunding_a_failed_discovery_returns_only_its_own_charges() {
        let budget = CatalogBudget::with_limit(100);
        let a = budget.child();
        let b = budget.child();
        a.charge(60).unwrap();
        b.charge(30).unwrap();
        a.refund();
        assert_eq!(budget.remaining(), 70);
        a.refund();
        assert_eq!(budget.remaining(), 70);
        b.charge(70).unwrap();
        assert_eq!(budget.remaining(), 0);
    }

    #[test]
    fn a_fixed_charge_survives_a_refund() {
        let budget = CatalogBudget::with_limit(100);
        let a = budget.child();
        a.charge_fixed(40).unwrap();
        a.charge(10).unwrap();
        a.refund();
        assert_eq!(budget.remaining(), 60);
    }

    #[test]
    fn page_cost_includes_decoded_structure_strings_and_cursors() {
        let budget = CatalogBudget::default();
        let batch = [json!({"sections": ["a", null]})];
        budget.charge_page(&batch, None).unwrap();
        let entries_cost = MAX_CATALOG_BYTES - budget.remaining();
        assert!(entries_cost > size_of_val(&batch) + "sections".len() + 1);
        let cursor = String::from("page-two");
        let cursor_cost = 2 * (size_of::<String>() + cursor.capacity());
        let exact = CatalogBudget::with_limit(entries_cost + cursor_cost);
        exact.charge_page(&batch, Some(&cursor)).unwrap();
        assert_eq!(exact.remaining(), 0);
        let short = CatalogBudget::with_limit(entries_cost + cursor_cost - 1);
        assert!(short.charge_page(&batch, Some(&cursor)).is_err());
        assert_eq!(short.remaining(), entries_cost + cursor_cost - 1);
    }
}
