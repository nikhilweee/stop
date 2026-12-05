//! Columns a table can show and sort by, and the user's pick of them.

use std::cmp::Reverse;

use serde::{Deserialize, Serialize};

use crate::slurm::{Rows, SlurmNum};

/// What a cell sorts by, so `8:00:00` sorts before `1-00:00:00` and `16` after `8`.
/// Blank cells sort first, then numbers, then text.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    Blank,
    Num(i64),
    Text(String),
}

impl Key {
    pub fn text(s: &str) -> Self {
        if s.is_empty() {
            Key::Blank
        } else {
            Key::Text(s.to_lowercase())
        }
    }

    pub fn num(n: Option<i64>) -> Self {
        n.map_or(Key::Blank, Key::Num)
    }

    /// Limits: `UNLIMITED` is the longest.
    pub fn limit(n: SlurmNum) -> Self {
        if n.infinite {
            Key::Num(i64::MAX)
        } else {
            Key::num(n.value())
        }
    }

    /// Usage by how full it is, the way its bar reads; nothing to use is blank.
    pub fn ratio((used, total): (u64, u64)) -> Self {
        (used * 1000)
            .checked_div(total)
            .map_or(Key::Blank, |r| Key::Num(r as i64))
    }
}

/// One column of a table over items `T`, given shared context `C` (such as the time now).
pub struct Column<T: ?Sized, C: ?Sized> {
    pub name: &'static str,
    /// Shown until the user says otherwise.
    pub shown: bool,
    pub cell: fn(&T, &C) -> String,
    /// None sorts by the cell's own text.
    key: Option<fn(&T, &C) -> Key>,
}

impl<T: ?Sized, C: ?Sized> Column<T, C> {
    /// A column that sorts by what it shows: whole numbers as numbers, else alphabetically.
    pub const fn text(name: &'static str, cell: fn(&T, &C) -> String) -> Self {
        Self {
            name,
            shown: true,
            cell,
            key: None,
        }
    }

    /// A column that sorts by an underlying value, such as seconds or a state's rank.
    pub const fn keyed(
        name: &'static str,
        cell: fn(&T, &C) -> String,
        key: fn(&T, &C) -> Key,
    ) -> Self {
        Self {
            name,
            shown: true,
            cell,
            key: Some(key),
        }
    }

    fn key(&self, item: &T, ctx: &C) -> Key {
        match self.key {
            Some(key) => key(item, ctx),
            None => {
                let cell = (self.cell)(item, ctx);
                cell.parse().map_or_else(|_| Key::text(&cell), Key::Num)
            }
        }
    }
}

/// Off until picked in the `o` list.
pub const fn hidden<T: ?Sized, C: ?Sized>(mut column: Column<T, C>) -> Column<T, C> {
    column.shown = false;
    column
}

/// A table's columns and sort as saved in the config file. Names, so the file stays
/// readable and survives columns being added.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    pub columns: Vec<String>,
    pub sort: String,
    pub reverse: bool,
}

/// The user's pick for one table, as indexes into its column list.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    /// Every column in display order, each with whether it is shown.
    pub order: Vec<(usize, bool)>,
    pub sort: usize,
    pub reverse: bool,
}

impl View {
    /// Resolves saved names against `columns`, returning names it did not recognise.
    /// Columns missing from the saved list go after it, hidden.
    pub fn new<T: ?Sized, C: ?Sized>(
        columns: &[Column<T, C>],
        saved: &Saved,
    ) -> (Self, Vec<String>) {
        let find = |name: &str| columns.iter().position(|c| c.name == name);
        let mut unknown = Vec::new();
        let mut order: Vec<(usize, bool)> = Vec::new();
        for name in &saved.columns {
            match find(name) {
                Some(i) if !order.iter().any(|&(j, _)| j == i) => order.push((i, true)),
                Some(_) => {}
                None => unknown.push(name.clone()),
            }
        }
        let picked = !order.is_empty();
        for (i, c) in columns.iter().enumerate() {
            if !order.iter().any(|&(j, _)| j == i) {
                order.push((i, !picked && c.shown));
            }
        }
        let sort = match saved.sort.as_str() {
            "" => 0,
            name => find(name).unwrap_or_else(|| {
                unknown.push(name.to_string());
                0
            }),
        };
        let view = View {
            order,
            sort,
            reverse: saved.reverse,
        };
        (view, unknown)
    }

    pub fn save<T: ?Sized, C: ?Sized>(&self, columns: &[Column<T, C>]) -> Saved {
        Saved {
            columns: self
                .visible()
                .into_iter()
                .map(|i| columns[i].name.to_string())
                .collect(),
            sort: columns[self.sort].name.to_string(),
            reverse: self.reverse,
        }
    }

    pub fn visible(&self) -> Vec<usize> {
        self.order
            .iter()
            .filter(|&&(_, shown)| shown)
            .map(|&(i, _)| i)
            .collect()
    }

    /// Sorts by `column`, or reverses the sort when it already is the sort column.
    pub fn sort_by(&mut self, column: usize) {
        if self.sort == column {
            self.reverse = !self.reverse;
        } else {
            self.sort = column;
            self.reverse = false;
        }
    }

    /// Moves the sort to the shown column `delta` places away, wrapping around.
    pub fn shift_sort(&mut self, delta: isize) {
        let visible = self.visible();
        let at = visible.iter().position(|&i| i == self.sort);
        let n = visible.len() as isize;
        let next = match at {
            Some(at) => (at as isize + delta).rem_euclid(n),
            // A hidden sort column: start from whichever end the arrow points away from.
            None if delta > 0 => 0,
            None => n - 1,
        };
        self.sort = visible[next as usize];
        self.reverse = false;
    }

    /// Shows or hides the column at `pos` in `order`; the last shown column stays.
    pub fn toggle(&mut self, pos: usize) {
        let shown = self.order[pos].1;
        if shown && self.visible().len() == 1 {
            return;
        }
        self.order[pos].1 = !shown;
    }

    /// Swaps the column at `pos` with its neighbour; returns where it ended up.
    pub fn shift(&mut self, pos: usize, delta: isize) -> usize {
        let to = (pos as isize + delta).clamp(0, self.order.len() as isize - 1) as usize;
        self.order.swap(pos, to);
        to
    }

    /// Header labels for the shown columns; the sort column gets an arrow.
    pub fn header<T: ?Sized, C: ?Sized>(&self, columns: &[Column<T, C>]) -> Vec<String> {
        self.visible()
            .into_iter()
            .map(|i| {
                let name = columns[i].name;
                if i == self.sort {
                    format!("{name} {}", self.arrow())
                } else {
                    name.to_string()
                }
            })
            .collect()
    }

    pub fn arrow(&self) -> &'static str {
        if self.reverse { "↓" } else { "↑" }
    }

    pub fn names<T: ?Sized, C: ?Sized>(&self, columns: &[Column<T, C>]) -> Vec<&'static str> {
        self.visible()
            .into_iter()
            .map(|i| columns[i].name)
            .collect()
    }

    pub fn rows<T: ?Sized, C: ?Sized>(
        &self,
        columns: &[Column<T, C>],
        items: &[&T],
        ctx: &C,
    ) -> Rows {
        let visible = self.visible();
        items
            .iter()
            .map(|item| {
                visible
                    .iter()
                    .map(|&i| (columns[i].cell)(item, ctx))
                    .collect()
            })
            .collect()
    }

    /// Keeps items whose shown cells contain every word of `filter`, ignoring case.
    pub fn filter<T: ?Sized, C: ?Sized>(
        &self,
        columns: &[Column<T, C>],
        items: &mut Vec<&T>,
        ctx: &C,
        filter: &str,
    ) {
        let words: Vec<String> = filter
            .split(' ')
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect();
        if words.is_empty() {
            return;
        }
        let visible = self.visible();
        items.retain(|item| {
            let cells: Vec<String> = visible
                .iter()
                .map(|&i| (columns[i].cell)(item, ctx).to_lowercase())
                .collect();
            words
                .iter()
                .all(|w| cells.iter().any(|c| c.contains(w.as_str())))
        });
    }

    /// Stable, so ties keep the order the items came in.
    pub fn sort<T: ?Sized, C: ?Sized>(&self, columns: &[Column<T, C>], items: &mut [&T], ctx: &C) {
        let column = &columns[self.sort];
        if self.reverse {
            items.sort_by_cached_key(|item| Reverse(column.key(item, ctx)));
        } else {
            items.sort_by_cached_key(|item| column.key(item, ctx));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Pair = (i64, &'static str);

    const COLUMNS: &[Column<Pair, ()>] = &[
        Column::keyed("N", |p, _| p.0.to_string(), |p, _| Key::Num(p.0)),
        Column::text("S", |p, _| p.1.to_string()),
        hidden(Column::text("Extra", |_, _| String::new())),
    ];

    fn view(saved: Saved) -> View {
        View::new(COLUMNS, &saved).0
    }

    #[test]
    fn keys_order_blank_numbers_text() {
        assert!(Key::Blank < Key::Num(-5));
        assert!(Key::Num(480) < Key::Num(1440));
        assert!(Key::Num(i64::MAX) < Key::text("a"));
        assert_eq!(Key::text("GPU"), Key::text("gpu"));
        assert_eq!(Key::ratio((1, 0)), Key::Blank);
        assert!(Key::ratio((1, 2)) > Key::ratio((10, 100)));
    }

    #[test]
    fn defaults_and_unknown_names() {
        let v = view(Saved::default());
        assert_eq!(v.visible(), [0, 1]);
        assert_eq!((v.sort, v.reverse), (0, false));
        let (v, unknown) = View::new(
            COLUMNS,
            &Saved {
                columns: vec!["Extra".into(), "Gone".into(), "N".into()],
                sort: "Nope".into(),
                reverse: true,
            },
        );
        assert_eq!(v.visible(), [2, 0], "saved order, others hidden");
        assert_eq!(unknown, ["Gone", "Nope"]);
        assert_eq!(v.sort, 0);
    }

    #[test]
    fn save_round_trips() {
        let mut v = view(Saved::default());
        v.toggle(2);
        v.shift(2, -1);
        v.shift(1, -1);
        v.sort_by(1);
        v.sort_by(1);
        let saved = v.save(COLUMNS);
        assert_eq!(saved.columns, ["Extra", "N", "S"]);
        assert_eq!((saved.sort.as_str(), saved.reverse), ("S", true));
        assert_eq!(view(saved), v);
    }

    #[test]
    fn sort_is_stable_both_ways() {
        let items: Vec<Pair> = vec![(2, "b"), (1, "a"), (2, "a"), (1, "b")];
        let mut refs: Vec<&Pair> = items.iter().collect();
        let mut v = view(Saved::default());
        v.sort(COLUMNS, &mut refs, &());
        assert_eq!(refs, [&(1, "a"), &(1, "b"), &(2, "b"), &(2, "a")]);
        v.sort_by(0);
        let mut refs: Vec<&Pair> = items.iter().collect();
        v.sort(COLUMNS, &mut refs, &());
        assert_eq!(
            refs,
            [&(2, "b"), &(2, "a"), &(1, "a"), &(1, "b")],
            "ties keep arrival order"
        );
    }

    #[test]
    fn header_marks_the_sort_column() {
        let mut v = view(Saved::default());
        assert_eq!(v.header(COLUMNS), ["N ↑", "S"]);
        v.shift_sort(1);
        v.sort_by(1);
        assert_eq!(v.header(COLUMNS), ["N", "S ↓"]);
        v.shift_sort(1);
        assert_eq!((v.sort, v.reverse), (0, false), "wraps around");
    }

    #[test]
    fn last_column_cannot_be_hidden() {
        let mut v = view(Saved::default());
        v.toggle(0);
        v.toggle(1);
        assert_eq!(v.visible(), [1]);
    }

    #[test]
    fn filter_needs_every_word_in_some_shown_cell() {
        let items: Vec<Pair> = vec![(12, "Alpha"), (3, "beta"), (31, "alphabet")];
        let v = view(Saved::default());
        let kept = |f: &str| {
            let mut refs: Vec<&Pair> = items.iter().collect();
            v.filter(COLUMNS, &mut refs, &(), f);
            refs.iter().map(|p| p.0).collect::<Vec<_>>()
        };
        assert_eq!(kept(""), [12, 3, 31]);
        assert_eq!(kept("ALPHA"), [12, 31]);
        assert_eq!(kept("alpha 3"), [31], "both words, any column");
        assert_eq!(kept("gamma"), Vec::<i64>::new());
    }
}
