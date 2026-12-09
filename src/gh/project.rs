//! `gh project item-list` → `Vec<Item>`.

use crate::model::{Board, BoardSpec, Item, ParentRef, SubIssues};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::HashMap;

/// Wire format of `gh project item-list --format json`. Kept private — callers
/// only ever see `model::Item`.
#[derive(Deserialize)]
struct RawList {
    items: Vec<RawItem>,
    /// Cards the query matched on GitHub, whatever `--limit` cut it to.
    #[serde(default, rename = "totalCount")]
    total_count: Option<usize>,
}

#[derive(Deserialize)]
struct RawItem {
    id: String,
    title: String,
    status: Option<String>,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    assignees: Vec<String>,
    content: Option<RawContent>,
}

/// `number`, `url` and `repository` (`owner/name`) live nested under `content`
/// (and are absent for drafts).
#[derive(Deserialize)]
struct RawContent {
    number: Option<u64>,
    url: Option<String>,
    repository: Option<String>,
}

fn parse(bytes: &[u8]) -> Result<Board> {
    let raw: RawList =
        serde_json::from_slice(bytes).context("parsing gh project item-list JSON")?;
    let fetched = raw.items.len();
    let items: Vec<Item> = raw
        .items
        .into_iter()
        .map(|r| Item {
            id: r.id,
            title: r.title,
            status: r.status,
            labels: r.labels,
            assignees: r.assignees,
            number: r.content.as_ref().and_then(|c| c.number),
            repository: r.content.as_ref().and_then(|c| c.repository.clone()),
            url: r.content.and_then(|c| c.url),
            parent: None,     // stitched on by `fetch_board`
            sub_issues: None, // likewise
        })
        .collect();
    Ok(Board {
        total: raw.total_count.unwrap_or(fetched).max(fetched),
        items,
    })
}

/// The Projects filter that leaves `statuses` off the wire, e.g.
/// `-status:Done,"Ready For Testing"`. Comma-separated values OR together, so
/// one negated qualifier drops every one of them; cards with *no* status still
/// match. Values are always quoted (spaces need it, and it's harmless
/// otherwise). The syntax has no escape for `"`, so a status containing one is
/// left out here — it's still hidden client-side, just fetched. Empty input →
/// empty query (every card).
pub fn status_exclusion_query<S: AsRef<str>>(statuses: &[S]) -> String {
    let values: Vec<String> = statuses
        .iter()
        .map(|s| s.as_ref().trim())
        .filter(|s| !s.is_empty() && !s.contains('"'))
        .map(|s| format!("\"{s}\""))
        .collect();
    if values.is_empty() {
        String::new()
    } else {
        format!("-status:{}", values.join(","))
    }
}

/// A board as listed by `gh project list` — enough for the wizard's picker.
#[derive(Debug, Clone)]
pub struct BoardSummary {
    pub number: u32,
    pub title: String,
}

#[derive(Deserialize)]
struct RawBoardList {
    projects: Vec<RawBoard>,
}

#[derive(Deserialize)]
struct RawBoard {
    number: u32,
    #[serde(default)]
    title: String,
    #[serde(default)]
    closed: bool,
}

/// List the (open) Projects v2 boards owned by `owner`, for the first-run wizard.
pub async fn list_boards(owner: &str) -> Result<Vec<BoardSummary>> {
    let bytes = super::run(&["project", "list", "--owner", owner, "--format", "json"]).await?;
    let raw: RawBoardList =
        serde_json::from_slice(&bytes).context("parsing gh project list JSON")?;
    Ok(raw
        .projects
        .into_iter()
        .filter(|b| !b.closed)
        .map(|b| BoardSummary {
            number: b.number,
            title: b.title,
        })
        .collect())
}

#[derive(Deserialize)]
struct RawFieldList {
    fields: Vec<RawField>,
}

#[derive(Deserialize)]
struct RawField {
    #[serde(default)]
    name: String,
    #[serde(default)]
    options: Vec<RawOption>,
}

#[derive(Deserialize)]
struct RawOption {
    name: String,
}

/// The `Status` single-select field's options, in board column order. Empty if
/// the board has no field named "Status". Seeds a new project's `status_order`.
pub async fn status_options(owner: &str, number: u32) -> Result<Vec<String>> {
    let num = number.to_string();
    let bytes = super::run(&[
        "project",
        "field-list",
        &num,
        "--owner",
        owner,
        "--format",
        "json",
    ])
    .await?;
    let raw: RawFieldList =
        serde_json::from_slice(&bytes).context("parsing gh project field-list JSON")?;
    Ok(raw
        .fields
        .into_iter()
        .find(|f| f.name.eq_ignore_ascii_case("Status"))
        .map(|f| f.options.into_iter().map(|o| o.name).collect())
        .unwrap_or_default())
}

/// Most cards fetched per board (`gh` pages through them 100 at a time). The
/// status filter keeps finished cards off the wire, so this bounds the *visible*
/// board; one that outgrows it is flagged via `Board::total`, never cut silently.
const BOARD_LIMIT: usize = 1000;

/// Cards per page of the sub-issue query — must match `first:` in
/// `PARENT_QUERY`.
const PARENT_PAGE: usize = 100;

/// `gh project item-list` arguments for `spec`; `--query` only when it filters.
fn item_list_args(spec: &BoardSpec) -> Vec<String> {
    let mut args: Vec<String> = [
        "project",
        "item-list",
        &spec.number.to_string(),
        "--owner",
        &spec.owner,
        "--format",
        "json",
        "--limit",
        &BOARD_LIMIT.to_string(),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if !spec.query.is_empty() {
        args.push("--query".into());
        args.push(spec.query.clone());
    }
    args
}

/// Fetch the cards matching `spec.query`, up to `BOARD_LIMIT`.
pub async fn item_list(spec: &BoardSpec) -> Result<Board> {
    let args = item_list_args(spec);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    parse(&super::run(&args).await?)
}

/// The parent/sub-issue tree for a board, as `child → parent`, plus each
/// issue's `subIssuesSummary`.
///
/// `gh project item-list` doesn't carry the sub-issue relationship, so this is a
/// separate GraphQL query over the same items, asking only for each issue's
/// `parent`. Inverting `parent` is far cheaper than walking `subIssues` per card
/// and gives the same tree for anything actually *on* the board.
///
/// `$OWNER` is substituted with `organization` or `user`: `projectV2` hangs off
/// both, but GraphQL has no single root field covering the two, and only the
/// caller's board tells us which the owner is.
///
/// `$filter` is the same Projects filter `item_list` passes as `--query`, so
/// this walks exactly the cards the board shows rather than paging through the
/// finished ones too. `subIssuesSummary` counts the children that filter leaves
/// out, which keeps a parent's `done/total` tally honest.
const PARENT_QUERY: &str = r#"
query($owner: String!, $number: Int!, $cursor: String, $filter: String) {
  $OWNER(login: $owner) {
    projectV2(number: $number) {
      items(first: 100, after: $cursor, query: $filter) {
        pageInfo { hasNextPage endCursor }
        nodes {
          content {
            ... on Issue {
              number
              repository { nameWithOwner }
              parent { number repository { nameWithOwner } }
              subIssuesSummary { total completed }
            }
          }
        }
      }
    }
  }
}"#;

#[derive(Deserialize)]
struct ParentResp {
    data: Option<ParentData>,
}

/// Only one of these is ever present — whichever root field the query asked for.
#[derive(Deserialize)]
struct ParentData {
    #[serde(default)]
    organization: Option<ProjectHolder>,
    #[serde(default)]
    user: Option<ProjectHolder>,
}

#[derive(Deserialize)]
struct ProjectHolder {
    #[serde(rename = "projectV2")]
    project: Option<ProjectItems>,
}

#[derive(Deserialize)]
struct ProjectItems {
    items: ItemsPage,
}

#[derive(Deserialize)]
struct ItemsPage {
    #[serde(rename = "pageInfo")]
    page_info: PageInfo,
    nodes: Vec<ParentNode>,
}

#[derive(Deserialize)]
struct PageInfo {
    #[serde(rename = "hasNextPage")]
    has_next_page: bool,
    #[serde(rename = "endCursor")]
    end_cursor: Option<String>,
}

/// `content` is `{}` for drafts and PRs — the `... on Issue` fragment simply
/// contributes nothing, so every field is optional.
#[derive(Deserialize)]
struct ParentNode {
    #[serde(default)]
    content: Option<ParentContent>,
}

#[derive(Deserialize)]
struct ParentContent {
    #[serde(default)]
    number: Option<u64>,
    #[serde(default)]
    repository: Option<RawRepo>,
    #[serde(default)]
    parent: Option<RawParent>,
    #[serde(default, rename = "subIssuesSummary")]
    sub_issues: Option<RawSubIssues>,
}

#[derive(Deserialize)]
struct RawSubIssues {
    total: usize,
    completed: usize,
}

/// What the sub-issue query yields, keyed by each issue's `(repo, number)`.
#[derive(Default)]
pub struct ParentLinks {
    /// `child → parent`.
    pub parents: HashMap<ParentRef, ParentRef>,
    /// Sub-issue counts, for issues that have any.
    pub summaries: HashMap<ParentRef, SubIssues>,
}

#[derive(Deserialize)]
struct RawRepo {
    #[serde(rename = "nameWithOwner")]
    name_with_owner: String,
}

#[derive(Deserialize)]
struct RawParent {
    number: u64,
    repository: RawRepo,
}

/// One page of the parent query, folded into `out`. Returns the next cursor.
fn fold_page(bytes: &[u8], out: &mut ParentLinks) -> Result<Option<String>> {
    let resp: ParentResp =
        serde_json::from_slice(bytes).context("parsing project sub-issue GraphQL JSON")?;
    let holder = resp
        .data
        .and_then(|d| d.organization.or(d.user))
        .and_then(|h| h.project);
    // A null owner/project means we asked the wrong root field — the caller
    // retries with the other one rather than treating it as an empty board.
    let Some(page) = holder.map(|p| p.items) else {
        anyhow::bail!("project not found under this owner kind");
    };

    for node in page.nodes {
        let Some(content) = node.content else {
            continue;
        };
        let (Some(number), Some(repo)) = (content.number, content.repository) else {
            continue;
        };
        let key = ParentRef {
            repository: repo.name_with_owner,
            number,
        };
        if let Some(s) = content.sub_issues.filter(|s| s.total > 0) {
            out.summaries.insert(
                key.clone(),
                SubIssues {
                    completed: s.completed,
                    total: s.total,
                },
            );
        }
        if let Some(parent) = content.parent {
            out.parents.insert(
                key,
                ParentRef {
                    repository: parent.repository.name_with_owner,
                    number: parent.number,
                },
            );
        }
    }
    Ok(page
        .page_info
        .has_next_page
        .then_some(page.page_info.end_cursor)
        .flatten())
}

/// Page through the parent query for one owner kind (`organization` / `user`).
async fn parent_links_as(owner_field: &str, spec: &BoardSpec) -> Result<ParentLinks> {
    let query = PARENT_QUERY.replace("$OWNER", owner_field);
    // `-F` types its value (the Int the query declares); `-f` keeps a string, so
    // an all-digits login, cursor or filter can't be coerced into a number.
    let num = format!("number={}", spec.number);
    let owner_arg = format!("owner={}", spec.owner);
    let query_arg = format!("query={query}");
    let filter_arg = format!("filter={}", spec.query);

    let mut out = ParentLinks::default();
    let mut cursor: Option<String> = None;
    // Stop at the same card count `item_list` returns: links past it point at
    // cards the board view never shows, so they're not worth an extra request.
    for _ in 0..BOARD_LIMIT.div_ceil(PARENT_PAGE) {
        let mut args = vec![
            "api",
            "graphql",
            "-f",
            &owner_arg,
            "-F",
            &num,
            "-f",
            &query_arg,
            "-f",
            &filter_arg,
        ];
        let cursor_arg;
        if let Some(c) = &cursor {
            cursor_arg = format!("cursor={c}");
            args.push("-f");
            args.push(&cursor_arg);
        }
        let bytes = super::run(&args).await?;
        match fold_page(&bytes, &mut out)? {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    Ok(out)
}

/// The board's `child → parent` sub-issue links. Tries the owner as an org, then
/// as a user — `gh` exits non-zero on GraphQL's `NOT_FOUND` for the wrong one.
pub async fn parent_links(spec: &BoardSpec) -> Result<ParentLinks> {
    match parent_links_as("organization", spec).await {
        Ok(links) => Ok(links),
        Err(_) => parent_links_as("user", spec).await,
    }
}

/// Fold the sub-issue query's result onto the cards.
fn stitch(items: &mut [Item], links: &ParentLinks) {
    for it in items {
        let key = it.key();
        it.parent = key.as_ref().and_then(|k| links.parents.get(k).cloned());
        it.sub_issues = key.as_ref().and_then(|k| links.summaries.get(k).copied());
    }
}

/// `item_list`, plus the sub-issue tree stitched onto each card. The tree drives
/// the parent badge in the list and the parent / sub-issue lines in the detail
/// pane in every view, so it's always requested — one extra GraphQL query per
/// board refresh, on a 30-minute cadence.
///
/// The parent query is **best-effort**: if it fails, the board still loads with
/// every card top-level, which is exactly the pre-sub-issue behaviour. The
/// returned flag says whether the tree really came back, so a parent-less
/// snapshot isn't cached as if it had one.
pub async fn fetch_board(spec: &BoardSpec) -> Result<(Board, bool)> {
    let mut board = item_list(spec).await?;
    let Ok(links) = parent_links(spec).await else {
        return Ok((board, false));
    };
    stitch(&mut board.items, &links);
    Ok((board, true))
}

#[derive(Deserialize)]
struct RawAddedItem {
    id: String,
}

/// Add an existing issue (by its web `url`) to board `(owner, number)`, returning
/// the new project item id (`PVTI_…`) — the handle a status write needs. Requires
/// the `project` write scope.
pub async fn add_item(owner: &str, number: u32, issue_url: &str) -> Result<String> {
    let num = number.to_string();
    let bytes = super::run(&[
        "project", "item-add", &num, "--owner", owner, "--url", issue_url, "--format", "json",
    ])
    .await?;
    let raw: RawAddedItem =
        serde_json::from_slice(&bytes).context("parsing gh project item-add JSON")?;
    Ok(raw.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_captured_board_fixture() {
        let bytes = include_bytes!("../../tests/fixtures/board.json");
        let board = parse(bytes).expect("fixture should parse");
        let items = &board.items;
        assert!(!items.is_empty());
        // Real `gh` output carries `totalCount`; the fixture was trimmed to a few
        // cards from a 66-card board, which is exactly what a cut-off fetch
        // looks like.
        assert_eq!(board.total, 66);
        assert!(board.truncated());

        // Every item has an id and title.
        assert!(items.iter().all(|i| !i.id.is_empty()));
        assert!(items.iter().all(|i| !i.title.is_empty()));

        // At least one real issue carries a number sourced from `content`.
        assert!(items.iter().any(|i| i.number.is_some()));
        // Parents are stitched on separately, never by `item_list`.
        assert!(items.iter().all(|i| i.parent.is_none()));
        assert!(items.iter().all(|i| i.sub_issues.is_none()));
    }

    #[test]
    fn missing_total_count_falls_back_to_the_fetched_count() {
        let bytes = br#"{"items":[{"id":"PVTI_1","title":"a","status":"Ready"}]}"#;
        let board = parse(bytes).unwrap();
        assert_eq!(board.total, 1);
        assert!(!board.truncated());
    }

    #[test]
    fn total_count_flags_a_truncated_fetch() {
        let bytes = br#"{"items":[{"id":"PVTI_1","title":"a","status":null}],"totalCount":1300}"#;
        let board = parse(bytes).unwrap();
        assert_eq!(board.items.len(), 1);
        assert_eq!(board.total, 1300);
        assert!(board.truncated());
        // A card with no status parses as `None` — the filter must keep these.
        assert_eq!(board.items[0].status, None);
    }

    #[test]
    fn builds_the_status_exclusion_query() {
        assert_eq!(status_exclusion_query::<&str>(&[]), "");
        assert_eq!(status_exclusion_query(&["Done"]), r#"-status:"Done""#);
        // Several values share one negated qualifier (comma = OR), and names with
        // spaces are quoted.
        assert_eq!(
            status_exclusion_query(&["Done", "Ready For Testing"]),
            r#"-status:"Done","Ready For Testing""#
        );
        // Blank names and ones the syntax can't quote are skipped, not mangled.
        assert_eq!(
            status_exclusion_query(&["", "Say \"hi\"", "Done"]),
            r#"-status:"Done""#
        );
    }

    fn spec(query: &str) -> BoardSpec {
        BoardSpec {
            owner: "YasarMahomedAbbas".into(),
            number: 5,
            query: query.into(),
        }
    }

    #[test]
    fn item_list_passes_the_query_only_when_set() {
        let args = item_list_args(&spec(r#"-status:"Done""#));
        let q = args.iter().position(|a| a == "--query").expect("--query");
        assert_eq!(args[q + 1], r#"-status:"Done""#);
        let l = args.iter().position(|a| a == "--limit").unwrap();
        assert_eq!(args[l + 1], BOARD_LIMIT.to_string());

        assert!(!item_list_args(&spec("")).iter().any(|a| a == "--query"));
    }

    fn parent_ref(number: u64) -> ParentRef {
        ParentRef {
            repository: "WhiteWolfStudio/travel-smart".to_string(),
            number,
        }
    }

    #[test]
    fn folds_captured_sub_issue_fixture() {
        let bytes = include_bytes!("../../tests/fixtures/sub_issues.json");
        let mut out = ParentLinks::default();
        let cursor = fold_page(bytes, &mut out).expect("fixture should parse");
        let links = &out.parents;

        // Only sub-issues get an entry; top-level cards and the draft (whose
        // `content` is `{}`) contribute nothing.
        assert_eq!(links.len(), 3);
        assert_eq!(links.get(&parent_ref(1004)), Some(&parent_ref(1002)));
        assert_eq!(links.get(&parent_ref(1003)), Some(&parent_ref(1002)));
        assert_eq!(links.get(&parent_ref(1001)), Some(&parent_ref(999)));
        assert!(!links.contains_key(&parent_ref(423)));

        // `hasNextPage` hands back the cursor the next page resumes from.
        assert!(cursor.is_some());
    }

    #[test]
    fn fold_page_rejects_the_wrong_owner_kind() {
        // What GitHub returns when the board's owner is an org but we asked for
        // `user` — a null owner, not an empty board. Treating it as empty would
        // silently drop every link instead of retrying the other root field.
        let bytes = br#"{"data":{"user":null}}"#;
        let mut links = ParentLinks::default();
        assert!(fold_page(bytes, &mut links).is_err());
    }

    #[test]
    fn folds_sub_issue_summaries_and_stitches_them() {
        // A parent whose Done children were filtered out of the board still
        // reports them through `subIssuesSummary`.
        let bytes = br#"{"data":{"user":{"projectV2":{"items":{
            "pageInfo":{"hasNextPage":false,"endCursor":null},
            "nodes":[
              {"content":{"number":53,"repository":{"nameWithOwner":"o/r"},"parent":null,
                          "subIssuesSummary":{"total":4,"completed":3}}},
              {"content":{"number":60,"repository":{"nameWithOwner":"o/r"},
                          "parent":{"number":53,"repository":{"nameWithOwner":"o/r"}},
                          "subIssuesSummary":{"total":0,"completed":0}}},
              {"content":{}}
            ]}}}}}"#;
        let mut links = ParentLinks::default();
        assert_eq!(fold_page(bytes, &mut links).unwrap(), None);
        let key = |n| ParentRef {
            repository: "o/r".into(),
            number: n,
        };
        assert_eq!(links.parents.get(&key(60)), Some(&key(53)));
        assert_eq!(
            links.summaries.get(&key(53)),
            Some(&SubIssues {
                completed: 3,
                total: 4
            })
        );
        // A zero summary isn't stored: the card isn't a parent.
        assert!(!links.summaries.contains_key(&key(60)));

        let card = |n| Item {
            id: format!("PVTI_{n}"),
            number: Some(n),
            title: "t".into(),
            repository: Some("o/r".into()),
            status: None,
            labels: vec![],
            assignees: vec![],
            url: None,
            parent: None,
            sub_issues: None,
        };
        let mut items = vec![card(53), card(60)];
        stitch(&mut items, &links);
        assert_eq!(items[0].sub_issues.map(|s| s.total), Some(4));
        assert_eq!(items[1].parent, Some(key(53)));
    }
}
