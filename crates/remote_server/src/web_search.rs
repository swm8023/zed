use crate::HeadlessProject;
use anyhow::{Context as _, Result};
use gpui::{AppContext as _, AsyncApp, Entity};
use language::{Buffer, Capability};
use project::{
    ProjectPath, ProjectTransaction, WorktreeId,
    search::{SearchQuery, SearchResult, project_search_revision},
};
use rpc::{
    TypedEnvelope,
    proto::{self, Message as _, ProjectSearchPreviewProgress as Progress},
};
use std::{collections::HashSet, ops::Range};
use text::{Bias, Point};
use util::{paths::PathStyle, rel_path::RelPath};

const MAX_PREVIEW_LINE_BYTES: usize = 512;
const MAX_BATCH_BYTES: usize = 48 * 1024;
const MAX_QUERY_BYTES: usize = 512 * 1024;

impl HeadlessProject {
    pub(crate) async fn handle_search_project_previews(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::SearchProjectPreviews>,
        mut cx: AsyncApp,
    ) -> Result<async_channel::Receiver<Result<proto::ProjectSearchPreviewBatch>>> {
        let peer_id = envelope.original_sender_id.unwrap_or(envelope.sender_id);
        let request = envelope.payload;
        let query = request.query.context("Missing search query")?;
        anyhow::ensure!(query.query.len() <= 64 * 1024, "Search query is too long");
        let query = SearchQuery::from_proto(query, PathStyle::local())?;
        let (sender, receiver) = async_channel::bounded(2);
        let buffer_store = this.read_with(&cx, |project, _| project.buffer_store.clone());
        let search = this.update(&mut cx, |project, cx| {
            project::Search::local(
                project.fs.clone(),
                project.buffer_store.clone(),
                project.worktree_store.clone(),
                project::Search::MAX_SEARCH_RESULT_RANGES,
                cx,
            )
            .stream_as_ready()
            .into_handle(query, cx)
            .results(cx)
        });
        let task = cx.spawn(async move |cx| send_previews(search, sender, cx).await);
        buffer_store.update(&mut cx, |store, _| {
            store.register_ongoing_project_search((peer_id, request.handle), task);
        });
        Ok(receiver)
    }
}

async fn send_previews(
    search: project::SearchResults<SearchResult>,
    sender: async_channel::Sender<Result<proto::ProjectSearchPreviewBatch>>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let mut total_bytes = 0;
    let mut total_hits = 0;
    while let Ok(result) = search.rx.recv().await {
        let (buffer, ranges) = match result {
            SearchResult::Buffer { buffer, ranges } => (buffer, ranges),
            SearchResult::Searching | SearchResult::WaitingForScan => {
                let progress = if matches!(result, SearchResult::WaitingForScan) {
                    Progress::WaitingForScan
                } else {
                    Progress::Searching
                };
                sender.send(Ok(progress_batch(progress))).await?;
                continue;
            }
            SearchResult::LimitReached => {
                sender
                    .send(Ok(progress_batch(Progress::LimitReached)))
                    .await?;
                return Ok(());
            }
        };
        let Some((snapshot, path)) = buffer.read_with(cx, |buffer, cx| {
            let file = buffer.file()?;
            Some((
                buffer.snapshot(),
                proto::ProjectPath {
                    worktree_id: file.worktree_id(cx).to_proto(),
                    path: file.path().as_unix_str().to_owned(),
                },
            ))
        }) else {
            continue;
        };
        let (snapshot, revision) = cx
            .background_spawn(async move {
                let revision = project_search_revision(&snapshot);
                (snapshot, revision)
            })
            .await;
        let mut batch_bytes = 0;
        let mut batch = progress_batch(Progress::Searching);
        for range in ranges {
            let start: Point = snapshot.summary_for_anchor(&range.start);
            let end: Point = snapshot.summary_for_anchor(&range.end);
            let match_start = snapshot.point_to_offset(start);
            let match_end = snapshot.point_to_offset(end);
            let line_start = snapshot.point_to_offset(Point::new(start.row, 0));
            let line_end =
                snapshot.point_to_offset(Point::new(start.row, snapshot.line_len(start.row)));
            let preview_start = snapshot.clip_offset(
                line_start.max(match_start.saturating_sub(MAX_PREVIEW_LINE_BYTES / 2)),
                Bias::Right,
            );
            let preview_end = snapshot.clip_offset(
                line_end.min(preview_start + MAX_PREVIEW_LINE_BYTES),
                Bias::Left,
            );
            let hit = proto::ProjectSearchPreview {
                path: Some(path.clone()),
                line: snapshot
                    .text_for_range(preview_start..preview_end)
                    .collect(),
                highlight_start: match_start.saturating_sub(preview_start) as u32,
                highlight_end: (match_end.min(preview_end) - preview_start) as u32,
                row: start.row,
                column: start.column,
                end_row: end.row,
                end_column: end.column,
                revision: revision.to_vec(),
            };
            let hit_bytes = hit.encoded_len() + 6;
            if hit_bytes > MAX_BATCH_BYTES
                || total_bytes + hit_bytes > MAX_QUERY_BYTES
                || total_hits == project::Search::MAX_SEARCH_RESULT_RANGES
            {
                if !batch.hits.is_empty() {
                    sender.send(Ok(batch)).await?;
                }
                sender
                    .send(Ok(progress_batch(Progress::LimitReached)))
                    .await?;
                return Ok(());
            }
            if batch_bytes + hit_bytes > MAX_BATCH_BYTES {
                sender.send(Ok(batch)).await?;
                batch = progress_batch(Progress::Searching);
                batch_bytes = 0;
            }
            batch.hits.push(hit);
            batch_bytes += hit_bytes;
            total_bytes += hit_bytes;
            total_hits += 1;
        }
        if !batch.hits.is_empty() {
            sender.send(Ok(batch)).await?;
        }
    }
    Ok(())
}

fn progress_batch(progress: Progress) -> proto::ProjectSearchPreviewBatch {
    proto::ProjectSearchPreviewBatch {
        progress: progress as i32,
        hits: Vec::new(),
    }
}

impl HeadlessProject {
    pub(crate) async fn handle_read_project_search_context(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ReadProjectSearchContext>,
        mut cx: AsyncApp,
    ) -> Result<proto::ReadProjectSearchContextResponse> {
        let request = envelope.payload;
        let path = request.path.context("Missing project search file path")?;
        let path = ProjectPath {
            worktree_id: WorktreeId::from_proto(path.worktree_id),
            path: RelPath::from_unix_str(&path.path)?.into(),
        };
        let buffer_store = this.read_with(&cx, |project, _| project.buffer_store.clone());
        let buffer = buffer_store
            .update(&mut cx, |store, cx| store.open_buffer(path, cx))
            .await?;
        let snapshot = buffer.read_with(&cx, |buffer, _| buffer.snapshot());
        cx.background_spawn(async move {
            anyhow::ensure!(
                project_search_revision(&snapshot).as_slice() == request.revision,
                "The file changed. Search again to refresh the preview."
            );
            let point = Point::new(request.row, request.column);
            anyhow::ensure!(
                snapshot.clip_point(point, Bias::Left) == point,
                "Invalid search preview position"
            );
            let start_row = point.row.saturating_sub(2);
            let end_row = (point.row + 2).min(snapshot.max_point().row);
            let mut lines = Vec::with_capacity(5);
            for row in start_row..=end_row {
                let offset = snapshot.point_to_offset(Point::new(row, 0));
                let column = if row == point.row {
                    point
                        .column
                        .saturating_sub(MAX_PREVIEW_LINE_BYTES as u32 / 2)
                } else {
                    0
                };
                let start = snapshot.clip_offset(offset + column as usize, Bias::Right);
                let line_end = snapshot.point_to_offset(Point::new(row, snapshot.line_len(row)));
                let end =
                    snapshot.clip_offset(line_end.min(start + MAX_PREVIEW_LINE_BYTES), Bias::Left);
                lines.push(snapshot.text_for_range(start..end).collect());
            }
            Ok(proto::ReadProjectSearchContextResponse { start_row, lines })
        })
        .await
    }

    pub(crate) async fn handle_replace_project_search_matches(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ReplaceProjectSearchMatches>,
        mut cx: AsyncApp,
    ) -> Result<proto::ReplaceProjectSearchMatchesResponse> {
        let peer_id = envelope.original_sender_id.unwrap_or(envelope.sender_id);
        let request = envelope.payload;
        anyhow::ensure!(
            request.encoded_len() <= MAX_QUERY_BYTES + 128 * 1024,
            "Search replacement request is too large"
        );
        let query = request.query.context("Missing search query")?;
        anyhow::ensure!(query.query.len() <= 64 * 1024, "Search query is too long");
        anyhow::ensure!(
            request.replacement.len() <= 64 * 1024,
            "Replacement is too long"
        );
        let query = SearchQuery::from_proto(query, PathStyle::local())?
            .with_replacement(request.replacement);
        let buffer_store = this.read_with(&cx, |project, _| project.buffer_store.clone());
        let mut seen_paths = HashSet::new();
        let mut count = 0;
        let mut replacement_bytes = 0;
        let mut updates = Vec::new();
        for file in request.files {
            count += file.ranges.len();
            anyhow::ensure!(
                count <= project::Search::MAX_SEARCH_RESULT_RANGES,
                "Too many replacement ranges"
            );
            anyhow::ensure!(
                file.revision.len() == 32,
                "Missing project search file revision"
            );
            let path = file.path.context("Missing project search file path")?;
            let path = ProjectPath {
                worktree_id: WorktreeId::from_proto(path.worktree_id),
                path: RelPath::from_unix_str(&path.path)?.into(),
            };
            anyhow::ensure!(
                seen_paths.insert(path.clone()),
                "Duplicate project search file"
            );
            let buffer = buffer_store
                .update(&mut cx, |store, cx| store.open_buffer(path.clone(), cx))
                .await?;
            let snapshot = buffer.read_with(&cx, |buffer, _| buffer.snapshot());
            let version = snapshot.version().clone();
            let query = query.clone();
            let edits = cx
                .background_spawn(async move {
                    anyhow::ensure!(
                        project_search_revision(&snapshot).as_slice() == file.revision,
                        "Search results changed in {}. Search again before replacing.",
                        path.path.as_unix_str()
                    );
                    let matches = query.search(&snapshot, None).await;
                    let mut edits = Vec::with_capacity(file.ranges.len());
                    for range in file.ranges {
                        let start = Point::new(range.row, range.column);
                        let end = Point::new(range.end_row, range.end_column);
                        anyhow::ensure!(
                            start <= end
                                && snapshot.clip_point(start, Bias::Left) == start
                                && snapshot.clip_point(end, Bias::Left) == end,
                            "Invalid search replacement range"
                        );
                        let start_offset = snapshot.point_to_offset(start);
                        let end_offset = snapshot.point_to_offset(end);
                        anyhow::ensure!(
                            matches
                                .binary_search_by_key(&(start_offset, end_offset), |hit| {
                                    (hit.start, hit.end)
                                })
                                .is_ok(),
                            "Search result no longer matches"
                        );
                        let line_start = snapshot.point_to_offset(Point::new(start.row, 0));
                        let line_end = snapshot
                            .point_to_offset(Point::new(end.row, snapshot.line_len(end.row)));
                        let line = snapshot
                            .text_for_range(line_start..line_end)
                            .collect::<String>();
                        let replacement = query
                            .replacement_for(
                                &line,
                                start_offset - line_start..end_offset - line_start,
                            )
                            .context("Could not expand the search replacement")?
                            .into_owned();
                        edits.push((start_offset..end_offset, replacement));
                    }
                    edits.sort_unstable_by_key(|(range, _)| (range.start, range.end));
                    anyhow::ensure!(
                        edits
                            .windows(2)
                            .all(|edits| edits[0].0.end <= edits[1].0.start
                                && edits[0].0 != edits[1].0),
                        "Overlapping search replacement ranges"
                    );
                    Ok::<_, anyhow::Error>(edits)
                })
                .await?;
            replacement_bytes += edits.iter().map(|(_, text)| text.len()).sum::<usize>();
            anyhow::ensure!(
                replacement_bytes <= 2 * 1024 * 1024,
                "Replacement text limit exceeded"
            );
            updates.push((buffer, version, edits));
        }

        buffer_store.update(&mut cx, |store, cx| {
            for (buffer, version, _) in &updates {
                let buffer = buffer.read(cx);
                anyhow::ensure!(
                    buffer.version() == *version && buffer.capability() == Capability::ReadWrite,
                    "A search result changed or became read-only. Search again before replacing."
                );
            }
            let mut transaction = ProjectTransaction::default();
            for (buffer, _, edits) in updates {
                if let Some(edit) = apply_search_edits(&buffer, edits, cx) {
                    transaction.0.insert(buffer, edit);
                }
            }
            Ok(proto::ReplaceProjectSearchMatchesResponse {
                transaction: Some(store.serialize_project_transaction_for_peer(
                    transaction,
                    peer_id,
                    cx,
                )),
            })
        })
    }
}

fn apply_search_edits(
    buffer: &Entity<Buffer>,
    edits: Vec<(Range<usize>, String)>,
    cx: &mut gpui::App,
) -> Option<language::Transaction> {
    buffer.update(cx, |buffer, cx| {
        buffer.finalize_last_transaction();
        buffer.start_transaction();
        buffer.edit(edits, None, cx);
        buffer.end_transaction(cx)?;
        buffer.finalize_last_transaction().cloned()
    })
}
