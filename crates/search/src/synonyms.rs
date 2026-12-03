use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use anyhow::Context;
use rusqlite::{Connection, OpenFlags};

use crate::{QueryGroup, Terms, analyze, snowball};

pub struct Synonyms {
    alternatives: HashMap<Terms, Vec<Terms>>,
    max_length: usize,
}

impl Synonyms {
    pub fn load_sqlite(path: &Path) -> anyhow::Result<Self> {
        Self::load(path)
            .with_context(|| format!("не удалось загрузить RuWordNet из {}", path.display()))
    }

    fn load(path: &Path) -> anyhow::Result<Self> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.execute_batch("PRAGMA trusted_schema=OFF; BEGIN")?;
        let mut analyzer = snowball();
        let mut members = HashMap::<String, BTreeSet<Terms>>::new();
        let mut owners = HashMap::<Terms, Option<String>>::new();
        let mut senses = db.prepare("SELECT name, synset_id FROM sense")?;
        let mut rows = senses.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(0)?;
            let id: String = row.get(1)?;
            let key = analyze(&mut analyzer, &name);
            if key.is_empty() {
                continue;
            }
            members.entry(id.clone()).or_default().insert(key.clone());
            let owner = owners.entry(key).or_insert_with(|| Some(id.clone()));
            if owner.as_ref() != Some(&id) {
                *owner = None;
            }
        }
        anyhow::ensure!(!members.is_empty(), "пустой словарь RuWordNet");
        let mut edges = HashMap::<String, HashSet<String>>::new();
        let mut relations = db.prepare("SELECT left_id, right_id FROM pos_synonymy_relation")?;
        let mut rows = relations.query([])?;
        while let Some(row) = rows.next()? {
            let left: String = row.get(0)?;
            let right: String = row.get(1)?;
            edges.entry(left.clone()).or_default().insert(right.clone());
            edges.entry(right).or_default().insert(left);
        }
        let mut max_length = 1;
        let alternatives = owners
            .into_iter()
            .filter_map(|(original, owner)| {
                let id = owner?;
                let mut alternatives = members[&id].clone();
                for neighbor in edges.get(&id).into_iter().flatten() {
                    if let Some(words) = members.get(neighbor) {
                        alternatives.extend(words.iter().cloned());
                    }
                }
                alternatives.remove(&original);
                if alternatives.is_empty() {
                    return None;
                }
                max_length = max_length.max(original.len());
                Some((original, alternatives.into_iter().collect()))
            })
            .collect();
        Ok(Self {
            alternatives,
            max_length,
        })
    }

    pub(super) fn groups<'a>(&'a self, terms: &'a [String]) -> Vec<QueryGroup<'a>> {
        let mut groups = Vec::new();
        let mut start = 0;
        while start < terms.len() {
            let end = terms.len().min(start + self.max_length);
            if let Some((end, alternatives)) = (start + 1..=end).rev().find_map(|end| {
                self.alternatives
                    .get(&terms[start..end])
                    .map(|alts| (end, alts))
            }) {
                groups.push(QueryGroup {
                    original: &terms[start..end],
                    alternatives,
                });
                start = end;
            } else {
                groups.push(QueryGroup {
                    original: &terms[start..start + 1],
                    alternatives: &[],
                });
                start += 1;
            }
        }
        groups
    }
}
