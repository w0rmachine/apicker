use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PickerItem {
    pub text: String,
    pub path: String,
    pub icon: String,
    pub is_dir: bool,
    pub is_submenu: bool,
    pub target_source: Option<String>,
    pub score: i64,
}

/// Order of two results given as `(score, path)`: best score first, then the
/// shorter path, then alphabetically so that the order is always the same.
pub fn rank(a: (i64, &str), b: (i64, &str)) -> Ordering {
    b.0.cmp(&a.0)
        .then_with(|| a.1.len().cmp(&b.1.len()))
        .then_with(|| a.1.cmp(b.1))
}

/// Drop all but the first `limit` items by `order`, without sorting: a file
/// search can yield hundreds of thousands of items per keystroke.
pub fn keep_best<T>(items: &mut Vec<T>, limit: usize, order: impl Fn(&T, &T) -> Ordering) {
    if items.len() > limit {
        items.select_nth_unstable_by(limit, order);
        items.truncate(limit);
    }
}
