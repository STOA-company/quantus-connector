//! Strict pagination collector: incomplete, contradictory, cyclic, or truncated pages become `Observed::Unknown`.
use std::collections::BTreeSet;
use std::future::Future;

use qb_types::{time::UtcInstant, Observed};

/// Single page returned by a paginated upstream endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub end: bool,
    pub next_cursor: Option<String>,
    pub observed_at: UtcInstant,
}

/// Complete, verified result of collecting one or more pages ending in `end == true && next_cursor.is_none()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectedPages<T> {
    pub items: Vec<T>,
    pub pages_fetched: usize,
    pub last_observed_at: UtcInstant,
}

/// Collects pages until a terminal page (`end == true && next_cursor.is_none()`) is observed.
///
/// Any incomplete page (`end == false && next_cursor.is_none()` or blank cursor),
/// contradictory page (`end == true && next_cursor.is_some()`), cursor cycle,
/// page limit violation, or upstream `Observed::Unknown` returns `Observed::Unknown`
/// instead of partial items.
pub async fn collect_pages<T, F, Fut>(
    max_pages: usize,
    mut fetch_page: F,
) -> Observed<CollectedPages<T>>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: Future<Output = Observed<Page<T>>>,
{
    if max_pages == 0 {
        return Observed::Unknown {
            reason: "page_limit_exceeded".to_owned(),
        };
    }

    let mut items = Vec::new();
    let mut seen_cursors = BTreeSet::new();
    let mut cursor: Option<String> = None;
    let mut pages_fetched = 0usize;

    loop {
        if pages_fetched >= max_pages {
            return Observed::Unknown {
                reason: "page_limit_exceeded".to_owned(),
            };
        }

        let page = match fetch_page(cursor.clone()).await {
            Observed::Known(page) => page,
            Observed::Unknown { reason } => return Observed::Unknown { reason },
        };

        pages_fetched += 1;
        match (page.end, page.next_cursor) {
            (true, None) => {
                items.extend(page.items);
                return Observed::Known(CollectedPages {
                    items,
                    pages_fetched,
                    last_observed_at: page.observed_at,
                });
            }
            (true, Some(_)) => {
                return Observed::Unknown {
                    reason: "contradictory_page_end_with_cursor".to_owned(),
                };
            }
            (false, None) => {
                return Observed::Unknown {
                    reason: "incomplete_page_missing_cursor".to_owned(),
                };
            }
            (false, Some(next)) => {
                if next.trim().is_empty() {
                    return Observed::Unknown {
                        reason: "incomplete_page_empty_cursor".to_owned(),
                    };
                }
                if !seen_cursors.insert(next.clone()) {
                    return Observed::Unknown {
                        reason: "page_cursor_cycle".to_owned(),
                    };
                }
                items.extend(page.items);
                cursor = Some(next);
            }
        }
    }
}
