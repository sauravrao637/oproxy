use super::Exchange;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

/// Where an exchange stands among the others. Later ones have larger positions.
pub(super) type Position = u64;

/// How many dropped exchanges are remembered. Lists that ask less often start anew.
const REMEMBERED: usize = 4096;

/// The recorded exchanges, oldest first. Readers share them instead of copying them, and
/// dropping the oldest takes as long with ten exchanges as with a hundred thousand.
///
/// They are saved as a JSON object, with their ids as keys.
#[derive(Default, Deserialize)]
#[serde(from = "IndexMap<String, Arc<Exchange>>")]
pub(super) struct Exchanges {
    by_position: BTreeMap<Position, Arc<Exchange>>,
    positions: HashMap<String, Position>,
    next: Position,
    dropped: VecDeque<(DateTime<Utc>, String)>,
}

impl Exchanges {
    pub fn len(&self) -> usize {
        self.by_position.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = (Position, &Arc<Exchange>)> {
        self.by_position
            .iter()
            .map(|(at, exchange)| (*at, exchange))
    }

    pub fn position(&self, id: &str) -> Option<Position> {
        self.positions.get(id).copied()
    }

    pub fn get(&self, id: &str) -> Option<&Arc<Exchange>> {
        self.by_position.get(&self.position(id)?)
    }

    /// Copies the exchange first if somebody is reading it right now.
    pub fn at_mut(&mut self, position: Position) -> Option<&mut Exchange> {
        self.by_position.get_mut(&position).map(Arc::make_mut)
    }

    /// Adds an exchange, or takes the place of the one with the same id.
    pub fn insert(&mut self, exchange: Arc<Exchange>) -> (Position, Option<Arc<Exchange>>) {
        let position = self.position(&exchange.id).unwrap_or_else(|| {
            self.positions.insert(exchange.id.clone(), self.next);
            self.next += 1;
            self.next - 1
        });
        (position, self.by_position.insert(position, exchange))
    }

    pub fn pop_oldest(&mut self) -> Option<(Position, Arc<Exchange>)> {
        let (position, exchange) = self.by_position.pop_first()?;
        self.positions.remove(&exchange.id);
        self.dropped.truncate(REMEMBERED - 1);
        self.dropped.push_front((Utc::now(), exchange.id.clone()));
        Some((position, exchange))
    }

    /// The ids of exchanges that made room for others after `since`.
    pub fn dropped_since(&self, since: DateTime<Utc>) -> Vec<String> {
        let recent = self.dropped.iter().take_while(|(at, _)| *at > since);
        recent.map(|(_, id)| id.clone()).collect()
    }
}

impl Serialize for Exchanges {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter().map(|(_, exchange)| (&exchange.id, exchange)))
    }
}

impl From<IndexMap<String, Arc<Exchange>>> for Exchanges {
    fn from(saved: IndexMap<String, Arc<Exchange>>) -> Self {
        let mut exchanges = Self::default();
        for exchange in saved.into_values() {
            exchanges.insert(exchange);
        }
        exchanges
    }
}
