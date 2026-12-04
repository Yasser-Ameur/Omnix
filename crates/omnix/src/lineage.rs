//! A session's `parent` chain, walked with every way it can go wrong named:
//! a chain that reaches a top level session, one that loops back on itself,
//! one that reaches a log that cannot be read, and one longer than the cap.
//! The spawn gate and a hook's identity (`apps/omnix/src/turn.rs`) both
//! walk it, so neither reads a broken chain as a short one.

use std::collections::HashSet;

/// Where a walk up the `parent` chain ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Chain {
    /// A top level session: `ancestors` nearest first, the root last; empty
    /// when the session itself is top level.
    Root { ancestors: Vec<String> },
    /// `at` was met a second time, the session itself included.
    Cycle { at: String },
    /// `at`'s row could not be read.
    Unreadable { at: String },
    /// More than `cap` ancestors.
    TooDeep,
}

/// Walks up from `id`. `parent_of` answers `None` when a row cannot be
/// read, `Some(None)` at a top level session and `Some(Some(parent))`
/// otherwise; it is asked once per hop, at most `cap + 1` times.
pub fn walk(
    mut parent_of: impl FnMut(&str) -> Option<Option<String>>,
    id: &str,
    cap: usize,
) -> Chain {
    let mut seen = HashSet::from([id.to_string()]);
    let mut ancestors: Vec<String> = Vec::new();
    let mut current = id.to_string();
    loop {
        let parent = match parent_of(&current) {
            None => return Chain::Unreadable { at: current },
            Some(None) => return Chain::Root { ancestors },
            Some(Some(parent)) => parent,
        };
        if !seen.insert(parent.clone()) {
            return Chain::Cycle { at: parent };
        }
        if ancestors.len() == cap {
            return Chain::TooDeep;
        }
        ancestors.push(parent.clone());
        current = parent;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// `parent_of` over a table: a missing row is unreadable.
    fn over(rows: &[(&str, Option<&str>)]) -> impl FnMut(&str) -> Option<Option<String>> {
        let rows: HashMap<String, Option<String>> = rows
            .iter()
            .map(|(id, p)| (id.to_string(), p.map(str::to_string)))
            .collect();
        move |id| rows.get(id).cloned()
    }

    #[test]
    fn a_chain_to_a_top_level_session_lists_its_ancestors_nearest_first() {
        let rows = [("c", Some("b")), ("b", Some("a")), ("a", None)];
        assert_eq!(
            walk(over(&rows), "c", 3),
            Chain::Root {
                ancestors: vec!["b".into(), "a".into()]
            }
        );
        assert_eq!(walk(over(&rows), "a", 3), Chain::Root { ancestors: vec![] });
    }

    #[test]
    fn a_chain_that_loops_names_where_it_closes() {
        let rows = [("c", Some("b")), ("b", Some("a")), ("a", Some("b"))];
        assert_eq!(walk(over(&rows), "c", 10), Chain::Cycle { at: "b".into() });
        // A session naming itself, the seed of the seen set.
        assert_eq!(
            walk(over(&[("s", Some("s"))]), "s", 10),
            Chain::Cycle { at: "s".into() }
        );
    }

    #[test]
    fn a_row_that_cannot_be_read_names_itself() {
        let rows = [("c", Some("b"))];
        assert_eq!(
            walk(over(&rows), "c", 3),
            Chain::Unreadable { at: "b".into() }
        );
        assert_eq!(
            walk(over(&[]), "c", 3),
            Chain::Unreadable { at: "c".into() }
        );
    }

    /// Past `cap` ancestors the walk stops, however long the chain, and asks
    /// `parent_of` at most `cap + 1` times.
    #[test]
    fn a_chain_past_the_cap_is_too_deep() {
        let mut asked = 0;
        let endless = |id: &str| {
            asked += 1;
            Some(Some(format!("{id}x")))
        };
        assert_eq!(walk(endless, "s", 3), Chain::TooDeep);
        assert_eq!(asked, 4);
        let rows = [
            ("d", Some("c")),
            ("c", Some("b")),
            ("b", Some("a")),
            ("a", None),
        ];
        assert_eq!(
            walk(over(&rows), "d", 3),
            Chain::Root {
                ancestors: vec!["c".into(), "b".into(), "a".into()]
            }
        );
        assert_eq!(walk(over(&rows), "d", 2), Chain::TooDeep);
    }
}
