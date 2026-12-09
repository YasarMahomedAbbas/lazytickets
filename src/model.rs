//! Domain types. The `gh` wire format lives in the `gh` module; these are the
//! clean structs the rest of the app works on.

/// A single card on a GitHub Projects v2 board.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Item {
    /// Project item node id (`PVTI_…`) — stable handle for status writes (M6).
    #[allow(dead_code)] // read from M6 (status writes)
    pub id: String,
    /// Issue/PR number. `None` for draft items, which have no number.
    pub number: Option<u64>,
    pub title: String,
    /// `owner/name` of the item's repo, used to target `gh issue view --repo`.
    /// `None` for draft items.
    pub repository: Option<String>,
    /// Board Status column value, e.g. "In progress". `None` if unset.
    pub status: Option<String>,
    pub labels: Vec<String>,
    /// GitHub logins assigned to the item. Drives the `mine` preset.
    pub assignees: Vec<String>,
    /// Web URL. `None` for drafts.
    #[allow(dead_code)] // read from M2 (detail) / M7 (open in browser)
    pub url: Option<String>,
    /// The issue this card is a *sub-issue* of, when the board carries the
    /// parent/sub-issue tree. `None` for top-level cards, drafts, and every
    /// board fetched without the parent query (`serde(default)` so an older
    /// cached snapshot still deserialises).
    #[serde(default)]
    pub parent: Option<ParentRef>,
    /// GitHub's own count of this issue's sub-issues, from the sub-issue query.
    /// Unlike the board-wide tree it also counts children that aren't loaded —
    /// the board is fetched without its excluded statuses, so a parent's Done
    /// children are usually missing. `None` without the query / for drafts.
    #[serde(default)]
    pub sub_issues: Option<SubIssues>,
}

/// `subIssuesSummary`: how many sub-issues an issue has, and how many are closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SubIssues {
    pub completed: usize,
    pub total: usize,
}

/// Which slice of a board to fetch: its coordinate plus the Projects filter
/// (`gh project item-list --query`) that keeps hidden statuses off the wire.
/// It's the identity of a snapshot — the cache key and the poller's target — so
/// two projects on the same board with different exclusions never share one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardSpec {
    pub owner: String,
    pub number: u32,
    /// Projects filter syntax, e.g. `-status:Done`. Empty → every card.
    pub query: String,
}

/// A fetched board: the cards plus how many the filter matched in total, so a
/// board bigger than the fetch limit says so instead of being cut off silently.
#[derive(Debug, Clone, PartialEq)]
pub struct Board {
    pub items: Vec<Item>,
    /// Cards matching the query on GitHub. More than `items.len()` → truncated.
    pub total: usize,
}

impl Board {
    /// Whether the fetch stopped short of every matching card.
    pub fn truncated(&self) -> bool {
        self.total > self.items.len()
    }
}

/// A reference to another issue by `owner/name` + number — the key shape used to
/// match a sub-issue's parent back to a card on the board. Sub-issues can be
/// cross-repo, so the number alone isn't a unique handle.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ParentRef {
    pub repository: String,
    pub number: u64,
}

impl Item {
    /// The `(repo, number)` handle this card is addressed by, for matching
    /// sub-issues to their parent. `None` for drafts (no number, no repo).
    pub fn key(&self) -> Option<ParentRef> {
        Some(ParentRef {
            repository: self.repository.clone()?,
            number: self.number?,
        })
    }

    /// The `done/total` sub-issue tally for a parent card, given how many of its
    /// children are loaded and how many of those read as done. GitHub's summary
    /// covers the children the board fetch left out (their status is excluded);
    /// the loaded count covers boards fetched without the summary, and a child
    /// whose card says Done while its issue is still open. `None` → not a parent.
    pub fn sub_tally(&self, loaded_done: usize, loaded: usize) -> Option<(usize, usize)> {
        let (done, total) = match self.sub_issues {
            Some(s) => (s.completed.max(loaded_done), s.total.max(loaded)),
            None => (loaded_done, loaded),
        };
        (total > 0).then_some((done.min(total), total))
    }

    /// `#365` for issues, `—` for numberless drafts.
    pub fn number_label(&self) -> String {
        match self.number {
            Some(n) => format!("#{n}"),
            None => "—".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parent(summary: Option<(usize, usize)>) -> Item {
        Item {
            id: "PVTI_53".into(),
            number: Some(53),
            title: "parent".into(),
            repository: Some("o/r".into()),
            status: Some("Ready".into()),
            labels: vec![],
            assignees: vec![],
            url: None,
            parent: None,
            sub_issues: summary.map(|(completed, total)| SubIssues { completed, total }),
        }
    }

    #[test]
    fn sub_tally_counts_children_the_fetch_left_out() {
        // 1 open child loaded; its 3 Done siblings were filtered off the wire.
        // The tally still reads 3/4, not 0/1.
        assert_eq!(parent(Some((3, 4))).sub_tally(0, 1), Some((3, 4)));
        // Every child Done (none loaded): still a parent, fully done.
        assert_eq!(parent(Some((4, 4))).sub_tally(0, 0), Some((4, 4)));
        // A card that says Done while its issue is still open counts as done.
        assert_eq!(parent(Some((0, 2))).sub_tally(1, 2), Some((1, 2)));
        // No summary (older snapshot / failed query) → the loaded count.
        assert_eq!(parent(None).sub_tally(1, 3), Some((1, 3)));
        // Not a parent at all.
        assert_eq!(parent(None).sub_tally(0, 0), None);
    }
}
