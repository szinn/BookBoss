use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use bb_utils::{
    hash::hash_file,
    similarity::{author_similarity, combined_score, title_similarity},
    string::normalize_name,
};

use crate::{
    Error,
    book::{
        AuthorRole, Book, BookId, BookStatus, FileFormat, FileRole, IdentifierType, MetadataSource, NewAuthor, NewBook, NewGenre, NewPublisher, NewSeries,
        NewTag, book_slug,
    },
    catch_panic::catch_panic,
    event::EventService,
    format::FormatService,
    import::{ImportJob, ImportJobId, ImportSource, ImportStatus, import_message},
    message::{MessageSeverity, SystemMessageService, short_error},
    metadata::MetadataService,
    pipeline::ProviderBook,
    repository::{RepositoryService, read_only_transaction, transaction},
    storage::{BookSidecar, FileStoreService, SidecarAuthor, SidecarFile, SidecarIdentifier, SidecarSeries, trash_imported_file},
};

#[async_trait::async_trait]
#[cfg_attr(any(test, feature = "test-support"), mockall::automock)]
#[allow(unused_lifetimes, reason = "async_trait + mockall expansion emits a spurious 'life0 parameter")]
pub trait PipelineService: Send + Sync {
    /// Processes an import job through the full acquisition pipeline:
    /// dedup → extract → enrich → create book → stage files → write sidecar.
    ///
    /// Returns the updated import job with `NeedsReview` status and
    /// `candidate_book_id` set, or `Rejected` if the file is a duplicate.
    ///
    /// Once the import can be reviewed, this returns `Ok`: if storing the book
    /// file, the cover or the sidecar fails, a system message says so.
    ///
    /// After an error the import job is `Pending` with the error's text, so
    /// that it can be processed again.
    async fn process_job(&self, job: ImportJob) -> Result<ImportJob, Error>;

    /// Returns the human-readable names of all configured metadata providers,
    /// in priority order.
    fn list_provider_names(&self) -> Vec<&'static str>;
}

pub struct PipelineServiceImpl {
    repository_service: Arc<RepositoryService>,
    file_store: Arc<dyn FileStoreService>,
    format_service: Arc<dyn FormatService>,
    metadata_service: Arc<dyn MetadataService>,
    event_service: Arc<dyn EventService>,
    system_message_service: Arc<dyn SystemMessageService>,
}

impl PipelineServiceImpl {
    pub fn new(
        repository_service: Arc<RepositoryService>,
        file_store: Arc<dyn FileStoreService>,
        format_service: Arc<dyn FormatService>,
        metadata_service: Arc<dyn MetadataService>,
        event_service: Arc<dyn EventService>,
        system_message_service: Arc<dyn SystemMessageService>,
    ) -> Self {
        Self {
            repository_service,
            file_store,
            format_service,
            metadata_service,
            event_service,
            system_message_service,
        }
    }
}

/// Minimum title similarity score [0.0, 1.0] required for a provider result
/// to be accepted. Results below this threshold are discarded and embedded
/// metadata is used instead.
const MATCH_THRESHOLD: f32 = 0.5;

/// Parse image dimensions from raw bytes by inspecting format-specific headers.
/// Supports PNG, GIF, WebP (VP8/VP8L/VP8X), and JPEG (SOF markers).
/// Returns `None` if the format is unrecognised or the header is truncated.
#[must_use]
pub fn image_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    // PNG: 8-byte signature followed by IHDR (width at 16, height at 20)
    if data.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) && data.len() >= 24 {
        let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
        let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
        return Some((w, h));
    }
    // GIF: "GIF87a" / "GIF89a" + 2-byte LE width + 2-byte LE height at offset 6
    if (data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")) && data.len() >= 10 {
        let w = u32::from(u16::from_le_bytes([data[6], data[7]]));
        let h = u32::from(u16::from_le_bytes([data[8], data[9]]));
        return Some((w, h));
    }
    // WebP: RIFF....WEBP
    if data.len() >= 30 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        match &data[12..16] {
            b"VP8 " => {
                // Lossy: 14-bit LE width/height at offset 26/28 (mask 0x3FFF)
                let w = u32::from(u16::from_le_bytes([data[26], data[27]]) & 0x3FFF);
                let h = u32::from(u16::from_le_bytes([data[28], data[29]]) & 0x3FFF);
                return Some((w, h));
            }
            b"VP8L" if data.len() >= 25 => {
                // Lossless: packed bits at offset 21
                let bits = u32::from_le_bytes([data[21], data[22], data[23], data[24]]);
                let w = (bits & 0x3FFF) + 1;
                let h = ((bits >> 14) & 0x3FFF) + 1;
                return Some((w, h));
            }
            b"VP8X" => {
                // Extended: canvas width-1 (3 bytes LE) at 24, height-1 at 27
                let w = u32::from_le_bytes([data[24], data[25], data[26], 0]) + 1;
                let h = u32::from_le_bytes([data[27], data[28], data[29], 0]) + 1;
                return Some((w, h));
            }
            _ => {}
        }
    }
    // JPEG: scan for SOF marker (0xFF 0xCx, excluding DHT/DAC/RST variants)
    if data.starts_with(&[0xFF, 0xD8]) {
        let mut i = 2usize;
        while i + 3 < data.len() {
            if data[i] != 0xFF {
                break;
            }
            let marker = data[i + 1];
            if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) && i + 8 < data.len() {
                let h = u32::from(u16::from_be_bytes([data[i + 5], data[i + 6]]));
                let w = u32::from(u16::from_be_bytes([data[i + 7], data[i + 8]]));
                return Some((w, h));
            }
            if i + 3 >= data.len() {
                break;
            }
            let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
            if len < 2 {
                break;
            }
            i += 2 + len;
        }
    }
    None
}

/// Describes the parts of an import that could not be stored, for a system
/// message.
fn missing_parts_text(missing: &[(&str, Error)]) -> String {
    let parts: Vec<_> = missing.iter().map(|(part, _)| *part).collect();
    let errors: Vec<_> = missing.iter().map(|(_, error)| error.to_string()).collect();
    format!(
        "is ready for review, but these could not be stored: {}. {}",
        parts.join(", "),
        short_error(&errors.join("; "))
    )
}

/// Returns the minimum side of an image's dimensions, used for quality
/// comparison.
fn cover_min_side(data: &[u8]) -> u32 {
    image_dimensions(data).map_or(0, |(w, h)| w.min(h))
}

/// Priority order for breaking ties between providers with equal scores.
/// Lower value = preferred. Unknown providers fall back to `u8::MAX`.
fn provider_priority(name: &str) -> u8 {
    match name {
        "Hardcover" => 0,
        "Google Books" => 1,
        "Open Library" => 2,
        _ => u8::MAX,
    }
}

#[async_trait::async_trait]
impl PipelineService for PipelineServiceImpl {
    async fn process_job(&self, job: ImportJob) -> Result<ImportJob, Error> {
        // Guard: only process jobs in Pending state. A duplicate queue entry
        // (e.g. from startup re-enqueue racing with a reset job) must not
        // overwrite a job that is already mid-flight or complete.
        if job.status != ImportStatus::Pending {
            tracing::debug!(import_job_id = job.id, status = ?job.status, "skipping import job not in pending state");
            return Ok(job);
        }

        let job_id = job.id;
        // After a panic too, the next attempt must be able to run.
        match catch_panic(self.process_job_inner(job)).await {
            Ok(job) => Ok(job),
            Err(e) => {
                // Best-effort: reset the import job to Pending, or the next
                // attempt would skip it. Any secondary failure here is logged
                // and swallowed — we still return the original error to the
                // caller.
                self.try_reset_import_job(job_id, e.to_string()).await;
                Err(e)
            }
        }
    }

    fn list_provider_names(&self) -> Vec<&'static str> {
        self.metadata_service.list_provider_names()
    }
}

impl PipelineServiceImpl {
    async fn process_job_inner(&self, mut job: ImportJob) -> Result<ImportJob, Error> {
        // ── 1. Hash dedup: reject if file is already in the library
        // ───────────
        {
            let book_repo = self.repository_service.book_repository().clone();
            let file_hash = job.file_hash.clone();
            let existing = read_only_transaction(&**self.repository_service.repository(), |tx| {
                Box::pin(async move { book_repo.find_file_by_hash(tx, &file_hash).await })
            })
            .await?;

            if existing.is_some() {
                let import_job_repo = self.repository_service.import_job_repository().clone();
                job.status = ImportStatus::Rejected;
                job.error_message = Some("File already exists in library".to_string());
                let j = job;
                return transaction(&**self.repository_service.repository(), |tx| {
                    Box::pin(async move { import_job_repo.update_job(tx, j).await })
                })
                .await;
            }
        }

        // ── 2. Mark Extracting
        // ────────────────────────────────────────────────
        job = {
            let import_job_repo = self.repository_service.import_job_repository().clone();
            job.status = ImportStatus::Extracting;
            let j = job;
            transaction(&**self.repository_service.repository(), |tx| {
                Box::pin(async move { import_job_repo.update_job(tx, j).await })
            })
            .await?
        };

        // ── 3. Extract metadata from the e-book file
        // ──────────────────────────
        let path: PathBuf = job.file_path.clone().into();

        // Guard: if the file has disappeared or was replaced since the job was
        // queued, move the job to Error immediately, because no retry can help.
        // Replaced content must not be stored under the old file's hash; the
        // next scan queues it as a new import.
        let lost_file = if !self.file_store.source_file_exists(&path).await {
            Some(format!("file no longer exists at {}", path.display()))
        } else if hash_file(&path).await.map_err(|e| Error::Infrastructure(format!("file hashing failed: {e}")))? != job.file_hash {
            Some(format!("file was replaced after it was queued: {}", path.display()))
        } else {
            None
        };
        if let Some(message) = lost_file {
            let import_job_repo = self.repository_service.import_job_repository().clone();
            job.status = ImportStatus::Error;
            job.error_message = Some(message);
            let j = job;
            return transaction(&**self.repository_service.repository(), |tx| {
                Box::pin(async move { import_job_repo.update_job(tx, j).await })
            })
            .await;
        }

        let (detected_format, extracted) = self.format_service.extract_metadata(&path).await?;

        // ── 4. Mark Identifying
        // ───────────────────────────────────────────────
        job = {
            let import_job_repo = self.repository_service.import_job_repository().clone();
            job.status = ImportStatus::Identifying;
            let j = job;
            transaction(&**self.repository_service.repository(), |tx| {
                Box::pin(async move { import_job_repo.update_job(tx, j).await })
            })
            .await?
        };

        // ── 5. Enrich: query all providers concurrently, score results by
        // title    similarity, and pick the highest-scoring match above
        // the threshold.
        //
        // If the file already contains spinnaker:metadata it was previously
        // enriched by BookBoss. Treat the embedded metadata as authoritative
        // and skip all external providers.
        //
        // Cover selection: pick the largest image from any provider result
        // (subtask 5 will refine this to only consider confident providers).
        let (final_meta, cover_bytes, job_source) = {
            let embedded_cover = extracted.cover_bytes.clone();

            if extracted.has_spinnaker_metadata {
                (extracted, embedded_cover, ImportSource::Embedded)
            } else {
                // Spawn one task per provider and run all concurrently.
                let mut join_set = tokio::task::JoinSet::new();
                for provider in self.metadata_service.providers() {
                    let ex = extracted.clone();
                    join_set.spawn(async move {
                        let name = provider.name();
                        let result = provider.enrich(&ex).await;
                        (name, result)
                    });
                }

                // Collect successful results; log and discard errors.
                let mut provider_results: Vec<(&'static str, ProviderBook)> = Vec::new();
                while let Some(join_result) = join_set.join_next().await {
                    match join_result {
                        Ok((name, Ok(Some(pb)))) => provider_results.push((name, pb)),
                        Ok((name, Ok(None))) => tracing::debug!(provider = name, "provider returned no result"),
                        Ok((name, Err(e))) => tracing::warn!(provider = name, error = %e, "provider error during enrichment"),
                        Err(e) => tracing::warn!(error = %e, "provider task panicked during enrichment"),
                    }
                }

                // Score each result against the embedded title and primary
                // author. Scores are stored in a parallel vec
                // so they can be reused for both metadata
                // selection and cover selection below.
                let extracted_title = extracted.title.as_deref();
                let extracted_author = extracted
                    .authors
                    .as_deref()
                    .and_then(|a| a.iter().min_by_key(|a| a.sort_order))
                    .map(|a| a.name.as_str());
                let scores: Vec<f32> = provider_results
                    .iter()
                    .map(|(name, pb)| {
                        let t_score = match (extracted_title, pb.metadata.title.as_deref()) {
                            (Some(ext), Some(prov)) => title_similarity(ext, prov),
                            _ => 0.0,
                        };
                        let a_score = match (
                            extracted_author,
                            pb.metadata.authors.as_deref().and_then(|a| a.iter().min_by_key(|a| a.sort_order)),
                        ) {
                            (Some(ext), Some(prov)) => author_similarity(ext, &prov.name),
                            _ => 0.5,
                        };
                        let score = combined_score(t_score, a_score);
                        tracing::debug!(provider = name, title_score = t_score, author_score = a_score, score, "provider result scored");
                        score
                    })
                    .collect();

                // Pick the highest-scoring result above MATCH_THRESHOLD,
                // breaking ties by provider priority.
                let mut best_idx: Option<usize> = None;
                let mut best_score: f32 = -1.0;
                let mut best_priority = u8::MAX;
                for (i, (name, _)) in provider_results.iter().enumerate() {
                    let score = scores[i];
                    if score >= MATCH_THRESHOLD {
                        let priority = provider_priority(name);
                        #[allow(
                            clippy::float_cmp,
                            reason = "scores are computed by the same deterministic formula; exact equality is intentional"
                        )]
                        let is_better = score > best_score || (score == best_score && priority < best_priority);
                        if is_better {
                            best_score = score;
                            best_priority = priority;
                            best_idx = Some(i);
                        }
                    }
                }

                // Cover: pick the largest image from the embedded EPUB cover
                // and any provider that scored above
                // MATCH_THRESHOLD. Covers from providers that
                // failed to match are excluded.
                let mut best_cover = embedded_cover;
                let mut best_min_side = best_cover.as_deref().map_or(0, cover_min_side);
                let mut cover_source: Option<&str> = None;
                for ((name, pb), &score) in provider_results.iter().zip(scores.iter()) {
                    if score >= MATCH_THRESHOLD
                        && let Some(cover) = &pb.cover_bytes
                    {
                        let min_side = cover_min_side(cover);
                        if min_side > best_min_side {
                            best_min_side = min_side;
                            best_cover = Some(cover.clone());
                            cover_source = Some(name);
                        }
                    }
                }
                tracing::debug!(provider = cover_source, min_side = best_min_side, "cover selected");

                if let Some(idx) = best_idx {
                    let (source_name, pb) = provider_results.swap_remove(idx);
                    tracing::debug!(provider = source_name, score = best_score, "selected provider result");
                    let source = pb.source;
                    let mut metadata = pb.metadata;
                    // Preserve file-embedded fields not returned by the
                    // provider.
                    if let Some(extracted_ids) = &extracted.identifiers {
                        let provider_ids = metadata.identifiers.get_or_insert_with(Vec::new);
                        let existing_types: std::collections::HashSet<IdentifierType> = provider_ids.iter().map(|id| id.identifier_type.clone()).collect();
                        for id in extracted_ids {
                            if !existing_types.contains(&id.identifier_type) {
                                provider_ids.push(id.clone());
                            }
                        }
                    }
                    if metadata.publisher.is_none() {
                        metadata.publisher.clone_from(&extracted.publisher);
                    }
                    if metadata.language.is_none() {
                        metadata.language.clone_from(&extracted.language);
                    }
                    if metadata.genres.is_empty() {
                        metadata.genres.clone_from(&extracted.genres);
                    }
                    if metadata.tags.is_empty() {
                        metadata.tags.clone_from(&extracted.tags);
                    }
                    if metadata.page_count.is_none() {
                        metadata.page_count = extracted.page_count;
                    }
                    (metadata, best_cover, source)
                } else {
                    tracing::debug!("no provider result met match threshold; using embedded metadata");
                    (extracted, best_cover, ImportSource::Embedded)
                }
            }
        };
        let job_source = Some(job_source);

        // ── 7. Capture file size before the file is moved
        // ─────────────────────
        #[expect(
            clippy::cast_possible_wrap,
            reason = "file size stored as i64 in DB; files in practice will not exceed i64::MAX bytes"
        )]
        let file_size = tokio::fs::metadata(&path).await.map_or(0, |m| m.len() as i64);

        // ── 7a. Store original file in Originals/ before the transaction
        // ─────── Must happen before the DB transaction so the actual
        // filename (possibly collision-resolved) is available to pass
        // into add_book_file. Uses copy semantics — source file is
        // preserved for store_book_file.
        let intended_filename = path.file_name().and_then(|s| s.to_str()).unwrap_or("unknown").to_string();
        let actual_original_filename = self.file_store.store_original_file(&job.file_hash, &intended_filename, &path).await?;

        // ── 8. Determine title (fall back to filename stem)
        // ───────────────────
        let title = normalize_name(
            &final_meta
                .title
                .clone()
                .unwrap_or_else(|| path.file_stem().and_then(|s| s.to_str()).unwrap_or("Unknown").to_string()),
        );

        // ── 9. Map ImportSource → MetadataSource for the Book record
        // ──────────
        let book_metadata_source: Option<MetadataSource> = job_source.as_ref().map(|s| match s {
            ImportSource::Embedded => MetadataSource::Manual,
            ImportSource::OpenLibrary => MetadataSource::OpenLibrary,
            ImportSource::Hardcover => MetadataSource::Hardcover,
            ImportSource::GoogleBooks => MetadataSource::GoogleBooks,
        });

        // ── 10. Pre-build sidecar sub-structures from final_meta
        // ──────────────
        let sidecar_authors: Vec<SidecarAuthor> = final_meta
            .authors
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|a| SidecarAuthor {
                name: a.name.clone(),
                role: a.role.clone().unwrap_or(AuthorRole::Author),
                sort_order: a.sort_order,
                file_as: None,
            })
            .collect();

        let sidecar_identifiers: Vec<SidecarIdentifier> = final_meta
            .identifiers
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|i| SidecarIdentifier {
                identifier_type: i.identifier_type.clone(),
                value: i.value.clone(),
            })
            .collect();

        // ── 11. DB writes in a single transaction
        // ──────────────────────────────
        let book_repo = self.repository_service.book_repository().clone();
        let author_repo = self.repository_service.author_repository().clone();
        let series_repo = self.repository_service.series_repository().clone();
        let publisher_repo = self.repository_service.publisher_repository().clone();
        let genre_repo = self.repository_service.genre_repository().clone();
        let tag_repo = self.repository_service.tag_repository().clone();
        let import_job_repo = self.repository_service.import_job_repository().clone();

        let fm = final_meta.clone();
        let bms = book_metadata_source.clone();
        let has_cover = cover_bytes.is_some();
        let js = job_source.clone();
        let file_hash = job.file_hash.clone();
        let file_format = detected_format.clone();
        let original_filename = actual_original_filename.clone();
        let title_c = title.clone();
        let mut job_c = job;

        let (book, updated_job) = transaction(&**self.repository_service.repository(), |tx| {
            Box::pin(async move {
                // Find or create publisher
                let publisher_id = match &fm.publisher {
                    Some(name) => {
                        let name = normalize_name(name);
                        match publisher_repo.find_by_name(tx, &name).await? {
                            Some(p) => Some(p.id),
                            None => Some(publisher_repo.add_publisher(tx, NewPublisher { name }).await?.id),
                        }
                    }
                    None => None,
                };

                // Find or create series
                let (series_id, series_number) = match &fm.series_name {
                    Some(name) => {
                        let name = normalize_name(name);
                        let s = match series_repo.find_by_name(tx, &name).await? {
                            Some(s) => s,
                            None => series_repo.add_series(tx, NewSeries { name, description: None }).await?,
                        };
                        (Some(s.id), fm.series_number)
                    }
                    None => (None, None),
                };

                // Create the candidate book record
                let book = book_repo
                    .add_book(
                        tx,
                        NewBook {
                            title: title_c,
                            status: BookStatus::Incoming,
                            description: fm.description.clone(),
                            published_date: fm.published_date,
                            language: fm.language.clone(),
                            series_id,
                            series_number,
                            publisher_id,
                            page_count: fm.page_count,
                            rating: None,
                            metadata_source: bms,
                            has_cover,
                        },
                    )
                    .await?;

                // Record the book file — path set to the library-relative
                // location returned by store_original_file
                // (updated to full relative path in M9.3).
                book_repo
                    .add_book_file(tx, book.id, file_format, FileRole::Original, original_filename, file_size, file_hash)
                    .await?;

                // Find or create each author, then link to book.
                // Dedupe by resolved author id: source metadata can list the
                // same person twice (e.g. duplicate
                // <dc:creator> entries with/without a
                // role attribute, or providers returning duplicates), and the
                // book_authors PK is (book_id, author_id).
                let mut seen_author_ids = std::collections::HashSet::new();
                for a in fm.authors.as_deref().unwrap_or(&[]) {
                    let name = normalize_name(&a.name);
                    let author = match author_repo.find_by_name(tx, &name).await? {
                        Some(ex) => ex,
                        None => author_repo.add_author(tx, NewAuthor { name, bio: None }).await?,
                    };
                    if !seen_author_ids.insert(author.id) {
                        continue;
                    }
                    let role = a.role.clone().unwrap_or(AuthorRole::Author);
                    book_repo.add_book_author(tx, book.id, author.id, role, a.sort_order).await?;
                }

                // Add identifiers, deduplicating by type (keep first
                // occurrence)
                let mut seen_types = std::collections::HashSet::new();
                for id in fm.identifiers.as_deref().unwrap_or(&[]) {
                    if seen_types.insert(id.identifier_type.clone()) {
                        book_repo.add_book_identifier(tx, book.id, id.identifier_type.clone(), id.value.clone()).await?;
                    }
                }

                // Add genres. Dedupe by resolved genre id:
                // GenreRepository::find_by_name
                // is case-insensitive while normalize_name preserves case, so
                // two source strings differing only in case
                // (e.g. Open Library subjects "Fiction"
                // and "FICTION") resolve to the same row and violate (book_id,
                // genre_id).
                let mut seen_genre_ids = std::collections::HashSet::new();
                for name in &fm.genres {
                    let name = normalize_name(name);
                    if name.is_empty() {
                        continue;
                    }
                    let genre = match genre_repo.find_by_name(tx, &name).await? {
                        Some(g) => g,
                        None => genre_repo.add_genre(tx, NewGenre { name }).await?,
                    };
                    if !seen_genre_ids.insert(genre.id) {
                        continue;
                    }
                    book_repo.add_book_genre(tx, book.id, genre.id).await?;
                }

                // Add tags. Same case-insensitive find_by_name caveat as genres
                // above.
                let mut seen_tag_ids = std::collections::HashSet::new();
                for name in &fm.tags {
                    let name = normalize_name(name);
                    if name.is_empty() {
                        continue;
                    }
                    let tag = match tag_repo.find_by_name(tx, &name).await? {
                        Some(t) => t,
                        None => tag_repo.add_tag(tx, NewTag { name }).await?,
                    };
                    if !seen_tag_ids.insert(tag.id) {
                        continue;
                    }
                    book_repo.add_book_tag(tx, book.id, tag.id).await?;
                }

                // Advance import job to NeedsReview with candidate book linked
                job_c.status = ImportStatus::NeedsReview;
                job_c.candidate_book_id = Some(book.id);
                job_c.metadata_source = js;
                // Left by an earlier attempt that failed.
                job_c.error_message = None;
                let updated_job = import_job_repo.update_job(tx, job_c).await?;

                Ok((book, updated_job))
            })
        })
        .await?;

        // ── 12. Store the files. The import can be reviewed now, so nothing
        // that fails from here on may make the job fail.
        // ───────────────────────────────────────────
        let sidecar = BookSidecar {
            title: book.title.clone(),
            authors: sidecar_authors,
            description: final_meta.description,
            publisher: final_meta.publisher,
            published_date: final_meta.published_date,
            language: final_meta.language,
            identifiers: sidecar_identifiers,
            series: final_meta.series_name.map(|name| SidecarSeries {
                name,
                number: final_meta.series_number,
            }),
            genres: final_meta.genres.clone(),
            tags: final_meta.tags.clone(),
            page_count: final_meta.page_count,
            status: BookStatus::Incoming,
            metadata_source: book_metadata_source,
            files: vec![SidecarFile {
                format: detected_format.clone(),
                hash: updated_job.file_hash.clone(),
            }],
        };
        self.store_files(&updated_job, &book, detected_format, cover_bytes.as_deref(), &sidecar).await;

        self.event_service.notify_incoming_changed();

        Ok(updated_job)
    }

    /// Stores the book file, the cover and the sidecar of an import that can be
    /// reviewed. Each is tried even if another fails or panics. If any is
    /// missing afterwards, one system message lists them.
    async fn store_files(&self, import: &ImportJob, book: &Book, format: FileFormat, cover: Option<&[u8]>, sidecar: &BookSidecar) {
        let path = Path::new(&import.file_path);
        let mut missing: Vec<(&str, Error)> = Vec::new();

        let slug = book_slug(&book.title, sidecar.authors.first().map(|a| a.name.as_str()));
        if let Err(e) = catch_panic(async { self.file_store.store_book_file(book.token, &slug, format, path).await }).await {
            missing.push(("book file", e));
            // `Originals/` has a copy, which enrichment uses after approval.
            let trashed = catch_panic(async { Ok(trash_imported_file(self.file_store.as_ref(), path, &import.file_hash).await) }).await;
            if let Err(e) = trashed {
                tracing::warn!(import_job_id = import.id, error = %e, "failed to move the bookdrop file of an import to trash");
            }
        }

        if let Some(data) = cover
            && let Err(e) = catch_panic(async { self.file_store.store_cover(book.token, data).await }).await
        {
            missing.push(("cover", e));
            if let Err(e) = catch_panic(self.clear_has_cover(book.id)).await {
                tracing::warn!(book_id = book.id, error = %e, "failed to record that a book has no cover");
            }
        }

        let sidecar_written = catch_panic(async {
            let sidecar_path = self.file_store.metadata_path(book.token);
            self.format_service.write_sidecar(&sidecar_path, sidecar).await
        })
        .await;
        if let Err(e) = sidecar_written {
            missing.push(("metadata file", e));
        }

        if missing.is_empty() {
            return;
        }
        for (part, error) in &missing {
            tracing::warn!(import_job_id = import.id, part, %error, "failed to store a part of an import");
        }
        let message = import_message(path, MessageSeverity::Warning, &missing_parts_text(&missing));
        if let Err(e) = catch_panic(async { self.system_message_service.add_message(message).await }).await {
            tracing::warn!(import_job_id = import.id, error = %e, "failed to post a system message about missing files");
        }
    }

    /// Sets `has_cover` to false. Loads the book again, because a reviewer may
    /// already have changed or deleted it.
    async fn clear_has_cover(&self, book_id: BookId) -> Result<(), Error> {
        let book_repo = self.repository_service.book_repository().clone();
        transaction(&**self.repository_service.repository(), |tx| {
            Box::pin(async move {
                if let Some(book) = book_repo.find_by_id(tx, book_id).await? {
                    book_repo.update_book(tx, Book { has_cover: false, ..book }).await?;
                }
                Ok(())
            })
        })
        .await
    }

    /// Best-effort: if `process_job_inner` failed or panicked and the import
    /// job is still in an intermediate state, reset it to `Pending` so that the
    /// next attempt can process it. The scanner doesn't queue the file of a
    /// `Pending` import again. `ProcessImportHandler::on_failed` marks it as
    /// `Error` after the last attempt. Any failure here is logged and swallowed
    /// — the caller's original error is still returned.
    async fn try_reset_import_job(&self, job_id: ImportJobId, message: String) {
        let import_job_repo = self.repository_service.import_job_repository().clone();
        let outcome = transaction(&**self.repository_service.repository(), |tx| {
            let import_job_repo = import_job_repo.clone();
            let message = message.clone();
            Box::pin(async move {
                let Ok(Some(mut job)) = import_job_repo.find_by_id(tx, job_id).await else {
                    return Ok(());
                };
                if matches!(job.status, ImportStatus::Extracting | ImportStatus::Identifying) {
                    job.status = ImportStatus::Pending;
                    job.error_message = Some(message);
                    import_job_repo.update_job(tx, job).await?;
                }
                Ok::<(), Error>(())
            })
        })
        .await;
        if let Err(e) = outcome {
            tracing::warn!(import_job_id = job_id, error = %e, "failed to reset import job to Pending after an error");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
    };

    use bb_utils::hash::hash_bytes;
    use tempfile::tempdir;

    use super::{PipelineService, PipelineServiceImpl, cover_min_side, image_dimensions, missing_parts_text, provider_priority};
    use crate::{
        Error, RepositoryError,
        book::{Book, BookFile, BookStatus, FileFormat, repository::book::MockBookRepository},
        event::{AppEvent, create_event_service},
        format::MockFormatService,
        import::{ImportJob, ImportJobToken, ImportStatus, repository::import_job::MockImportJobRepository},
        message::{MessageSeverity, SystemMessage, service::MockSystemMessageService},
        metadata::create_metadata_service,
        pipeline::ExtractedMetadata,
        repository::testing::default_repository_service_builder,
        storage::MockFileStoreService,
    };

    // ── process_job ──────────────────────────────────────────────────────────

    /// An import of the file at `path`, with the hash of `content`.
    fn pending_import(path: &Path) -> ImportJob {
        let now = chrono::Utc::now();
        ImportJob {
            id: 1,
            version: 1,
            token: ImportJobToken::new(1),
            file_path: path.to_string_lossy().into_owned(),
            file_hash: hash_bytes(b"content"),
            file_format: FileFormat::Epub,
            detected_at: now,
            status: ImportStatus::Pending,
            candidate_book_id: None,
            metadata_source: None,
            error_message: None,
            reviewed_by: None,
            reviewed_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Runs an import that fails when its status is `failing_in`, and returns
    /// it as stored afterwards.
    async fn run_failing_import(failing_in: ImportStatus, fail: fn() -> Error) -> (Error, ImportJob) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("book.epub");
        std::fs::write(&path, b"content").unwrap();
        run_import(&path, failing_in, fail).await
    }

    /// Runs an import of the file at `path`, which must fail, and returns it as
    /// stored afterwards. The import's hash is that of `content`.
    async fn run_import(path: &Path, failing_in: ImportStatus, fail: fn() -> Error) -> (Error, ImportJob) {
        let job = pending_import(path);
        let stored = Arc::new(Mutex::new(job.clone()));
        let mut import_jobs = MockImportJobRepository::new();
        let updated = stored.clone();
        import_jobs.expect_update_job().returning(move |_, job| {
            updated.lock().unwrap().clone_from(&job);
            Box::pin(std::future::ready(Ok(job)))
        });
        let found = stored.clone();
        import_jobs
            .expect_find_by_id()
            .returning(move |_, _| Box::pin(std::future::ready(Ok(Some(found.lock().unwrap().clone())))));
        let mut books = MockBookRepository::new();
        books.expect_find_file_by_hash().returning(|_, _| Box::pin(std::future::ready(Ok(None))));
        let repository_service = default_repository_service_builder()
            .import_job_repository(Arc::new(import_jobs))
            .book_repository(Arc::new(books))
            .build()
            .expect("all fields provided");

        let mut formats = MockFormatService::new();
        formats.expect_extract_metadata().returning(move |_| {
            let result = if failing_in == ImportStatus::Extracting {
                Err(fail())
            } else {
                Ok((FileFormat::Epub, ExtractedMetadata::default()))
            };
            Box::pin(std::future::ready(result))
        });
        let mut file_store = MockFileStoreService::new();
        file_store.expect_source_file_exists().returning(|_| Box::pin(std::future::ready(true)));
        // The first step after the import is `Identifying` that can fail here.
        file_store
            .expect_store_original_file()
            .returning(move |_, _, _| Box::pin(std::future::ready(Err(fail()))));

        let pipeline = PipelineServiceImpl::new(
            Arc::new(repository_service),
            Arc::new(file_store),
            Arc::new(formats),
            create_metadata_service(),
            create_event_service(16),
            Arc::new(MockSystemMessageService::new()),
        );

        let error = pipeline.process_job(job).await.unwrap_err();
        let stored = stored.lock().unwrap().clone();
        (error, stored)
    }

    #[tokio::test]
    async fn an_import_that_fails_is_pending_again_with_its_error() {
        for failing_in in [ImportStatus::Extracting, ImportStatus::Identifying] {
            let (error, stored) = run_failing_import(failing_in.clone(), || Error::Validation("damaged".into())).await;

            assert!(matches!(error, Error::Validation(_)), "{failing_in}: {error:?}");
            assert_eq!(stored.status, ImportStatus::Pending, "{failing_in}");
            assert_eq!(stored.error_message.as_deref(), Some("Validation error: damaged"), "{failing_in}");
        }
    }

    #[tokio::test]
    async fn an_import_that_panics_is_pending_again_with_its_error() {
        for failing_in in [ImportStatus::Extracting, ImportStatus::Identifying] {
            let (error, stored) = run_failing_import(failing_in.clone(), || panic!("simulated")).await;

            assert!(matches!(error, Error::Infrastructure(_)), "{failing_in}: {error:?}");
            assert_eq!(stored.status, ImportStatus::Pending, "{failing_in}");
            assert_eq!(
                stored.error_message.as_deref(),
                Some("Infrastructure error: the job crashed: simulated"),
                "{failing_in}"
            );
        }
    }

    #[tokio::test]
    async fn an_import_whose_file_cannot_be_read_fails_before_extracting() {
        // A directory can be opened but not read, whoever runs the test.
        let dir = tempdir().unwrap();

        let (error, stored) = run_import(dir.path(), ImportStatus::Extracting, || panic!("must not extract")).await;

        assert!(error.to_string().contains("file hashing failed"), "{error}");
        assert_eq!(stored.status, ImportStatus::Pending);
        assert_eq!(stored.error_message, Some(error.to_string()));
    }

    // ── Storing the files of an import that can be reviewed ──────────────────

    #[derive(Clone, Copy, Debug)]
    enum Fault {
        Error,
        Panic,
    }

    impl Fault {
        fn happen(self, what: &str) -> Error {
            match self {
                Self::Error => Error::Infrastructure(format!("{what} simulated")),
                Self::Panic => panic!("{what} simulated"),
            }
        }

        /// The text of the error that this fault leads to.
        fn text(self, what: &str) -> String {
            match self {
                Self::Error => format!("Infrastructure error: {what} simulated"),
                Self::Panic => format!("Infrastructure error: the job crashed: {what} simulated"),
            }
        }
    }

    /// What goes wrong in the last step of an import.
    #[derive(Clone, Copy, Default)]
    struct Faults {
        book_file: Option<Fault>,
        cover: Option<Fault>,
        sidecar: Option<Fault>,
        trash: Option<Fault>,
        update_book: Option<Fault>,
        add_message: Option<Fault>,
        /// Another file takes the place of the bookdrop file.
        replace_file: bool,
    }

    /// An import after it was processed.
    struct Processed {
        result: Result<ImportJob, Error>,
        /// What was stored or trashed, in this order.
        stored: Vec<&'static str>,
        book: Book,
        messages: Vec<(String, MessageSeverity, String)>,
        incoming_changed: bool,
        /// The content of the file in the bookdrop.
        bookdrop_file: Option<Vec<u8>>,
    }

    impl Processed {
        fn assert_reviewable(&self) {
            let import = self.result.as_ref().unwrap();
            assert_eq!((import.status.clone(), import.candidate_book_id), (ImportStatus::NeedsReview, Some(1)));
            assert!(self.incoming_changed);
        }

        fn assert_only_message(&self, text: &str) {
            let expected = ("import.process".to_owned(), MessageSeverity::Warning, text.to_owned());
            assert_eq!(self.messages, [expected]);
        }
    }

    /// Processes an import of `dune.epub`, which has a cover. While the cover
    /// is being stored, a reviewer changes the book's description.
    async fn process_with(faults: Faults) -> Processed {
        let dir = tempdir().unwrap();
        let path = dir.path().join("dune.epub");
        std::fs::write(&path, b"content").unwrap();
        let stored = Arc::new(Mutex::new(Vec::new()));
        let book = Arc::new(Mutex::new(Book::fake(1, "unset", BookStatus::Incoming)));
        let messages = Arc::new(Mutex::new(Vec::new()));

        let mut import_jobs = MockImportJobRepository::new();
        import_jobs.expect_update_job().returning(|_, job| Box::pin(std::future::ready(Ok(job))));
        import_jobs.expect_find_by_id().returning(|_, _| Box::pin(std::future::ready(Ok(None))));

        let mut books = MockBookRepository::new();
        books.expect_find_file_by_hash().returning(|_, _| Box::pin(std::future::ready(Ok(None))));
        books
            .expect_add_book_file()
            .returning(|_, _, _, _, _, _, _| Box::pin(std::future::ready(Ok(BookFile::fake(1, "epub")))));
        let shared = book.clone();
        books.expect_add_book().returning(move |_, new| {
            let mut book = shared.lock().unwrap();
            book.title = new.title;
            book.has_cover = new.has_cover;
            Box::pin(std::future::ready(Ok(book.clone())))
        });
        let shared = book.clone();
        books
            .expect_find_by_id()
            .returning(move |_, _| Box::pin(std::future::ready(Ok(Some(shared.lock().unwrap().clone())))));
        let shared = book.clone();
        books.expect_update_book().returning(move |_, mut updated| {
            let result = if let Some(fault) = faults.update_book {
                Err(fault.happen("update"))
            } else {
                let mut book = shared.lock().unwrap();
                if updated.version == book.version {
                    updated.version += 1;
                    book.clone_from(&updated);
                    Ok(updated)
                } else {
                    Err(RepositoryError::Conflict.into())
                }
            };
            Box::pin(std::future::ready(result))
        });
        let repository_service = default_repository_service_builder()
            .import_job_repository(Arc::new(import_jobs))
            .book_repository(Arc::new(books))
            .build()
            .expect("all fields provided");

        let mut formats = MockFormatService::new();
        formats.expect_extract_metadata().returning(|_| {
            let metadata = ExtractedMetadata {
                cover_bytes: Some(b"cover".to_vec()),
                ..ExtractedMetadata::default()
            };
            Box::pin(std::future::ready(Ok((FileFormat::Epub, metadata))))
        });
        let shared = stored.clone();
        formats.expect_write_sidecar().returning(move |_, _| {
            let result = faults.sidecar.map_or(Ok(()), |f| Err(f.happen("sidecar")));
            if result.is_ok() {
                shared.lock().unwrap().push("sidecar");
            }
            Box::pin(std::future::ready(result))
        });

        let mut file_store = MockFileStoreService::new();
        file_store.expect_source_file_exists().returning(|_| Box::pin(std::future::ready(true)));
        file_store
            .expect_store_original_file()
            .returning(|_, _, _| Box::pin(std::future::ready(Ok("Originals/dune.epub".to_owned()))));
        file_store.expect_metadata_path().returning(|_| PathBuf::from("metadata.opf"));
        let shared = stored.clone();
        file_store.expect_store_book_file().returning(move |_, _, _, source| {
            if faults.replace_file {
                std::fs::write(source, b"new content").unwrap();
            }
            let result = if let Some(fault) = faults.book_file {
                Err(fault.happen("book"))
            } else {
                std::fs::remove_file(source).unwrap();
                shared.lock().unwrap().push("book");
                Ok("dune.epub".to_owned())
            };
            Box::pin(std::future::ready(result))
        });
        let (shared, reviewed) = (stored.clone(), book.clone());
        file_store.expect_store_cover().returning(move |_, _| {
            let mut book = reviewed.lock().unwrap();
            book.description = Some("by the reviewer".to_owned());
            book.version += 1;
            drop(book);
            let result = faults.cover.map_or(Ok(()), |f| Err(f.happen("cover")));
            if result.is_ok() {
                shared.lock().unwrap().push("cover");
            }
            Box::pin(std::future::ready(result))
        });
        let shared = stored.clone();
        file_store.expect_copy_to_bookdrop_trash().returning(move |_| {
            let result = faults.trash.map_or(Ok(()), |f| Err(f.happen("trash")));
            if result.is_ok() {
                shared.lock().unwrap().push("trash");
            }
            Box::pin(std::future::ready(result))
        });

        let mut message_service = MockSystemMessageService::new();
        let shared = messages.clone();
        message_service.expect_add_message().returning(move |new| {
            let result = if let Some(fault) = faults.add_message {
                Err(fault.happen("message"))
            } else {
                shared.lock().unwrap().push((new.source_task.clone(), new.severity, new.message.clone()));
                Ok(SystemMessage {
                    id: 1,
                    source_task: new.source_task,
                    severity: new.severity,
                    message: new.message,
                    created_at: chrono::Utc::now(),
                })
            };
            Box::pin(std::future::ready(result))
        });

        let event_service = create_event_service(16);
        let mut events = event_service.subscribe();
        let pipeline = PipelineServiceImpl::new(
            Arc::new(repository_service),
            Arc::new(file_store),
            Arc::new(formats),
            create_metadata_service(),
            event_service,
            Arc::new(message_service),
        );

        let result = pipeline.process_job(pending_import(&path)).await;

        let stored = stored.lock().unwrap().clone();
        let book = book.lock().unwrap().clone();
        let messages = messages.lock().unwrap().clone();
        Processed {
            result,
            stored,
            book,
            messages,
            incoming_changed: matches!(events.try_recv(), Ok(AppEvent::IncomingChanged)),
            bookdrop_file: std::fs::read(&path).ok(),
        }
    }

    #[tokio::test]
    async fn an_import_whose_files_are_stored_posts_no_message() {
        let processed = process_with(Faults::default()).await;

        processed.assert_reviewable();
        assert_eq!(processed.stored, ["book", "cover", "sidecar"]);
        assert_eq!(processed.messages, []);
        assert!(processed.book.has_cover);
    }

    #[tokio::test]
    async fn an_import_without_its_book_file_can_be_reviewed_and_the_bookdrop_file_is_trashed() {
        for fault in [Fault::Error, Fault::Panic] {
            let processed = process_with(Faults {
                book_file: Some(fault),
                ..Faults::default()
            })
            .await;

            processed.assert_reviewable();
            assert_eq!(processed.stored, ["trash", "cover", "sidecar"]);
            assert_eq!(processed.bookdrop_file, None);
            assert!(processed.book.has_cover);
            processed.assert_only_message(&format!(
                r#""dune.epub" is ready for review, but these could not be stored: book file. {}"#,
                fault.text("book")
            ));
        }
    }

    #[tokio::test]
    async fn an_import_without_its_cover_can_be_reviewed_and_only_has_cover_changes() {
        for fault in [Fault::Error, Fault::Panic] {
            let processed = process_with(Faults {
                cover: Some(fault),
                ..Faults::default()
            })
            .await;

            processed.assert_reviewable();
            assert_eq!(processed.stored, ["book", "sidecar"]);
            assert!(!processed.book.has_cover);
            assert_eq!(processed.book.description.as_deref(), Some("by the reviewer"));
            assert_eq!(processed.book.version, 3, "one change by the reviewer, one by the import");
            processed.assert_only_message(&format!(
                r#""dune.epub" is ready for review, but these could not be stored: cover. {}"#,
                fault.text("cover")
            ));
        }
    }

    #[tokio::test]
    async fn an_import_without_its_sidecar_can_be_reviewed() {
        for fault in [Fault::Error, Fault::Panic] {
            let processed = process_with(Faults {
                sidecar: Some(fault),
                ..Faults::default()
            })
            .await;

            processed.assert_reviewable();
            assert_eq!(processed.stored, ["book", "cover"]);
            assert!(processed.book.has_cover);
            processed.assert_only_message(&format!(
                r#""dune.epub" is ready for review, but these could not be stored: metadata file. {}"#,
                fault.text("sidecar")
            ));
        }
    }

    /// Nothing that fails after the import can be reviewed makes its job fail.
    #[tokio::test]
    async fn one_message_lists_everything_that_could_not_be_stored() {
        for fault in [Fault::Error, Fault::Panic] {
            let processed = process_with(Faults {
                book_file: Some(fault),
                cover: Some(fault),
                sidecar: Some(fault),
                trash: Some(fault),
                update_book: Some(fault),
                ..Faults::default()
            })
            .await;

            processed.assert_reviewable();
            assert_eq!(processed.stored, [""; 0]);
            assert_eq!(processed.bookdrop_file.as_deref(), Some(&b"content"[..]));
            processed.assert_only_message(&format!(
                r#""dune.epub" is ready for review, but these could not be stored: book file, cover, metadata file. {}; {}; {}"#,
                fault.text("book"),
                fault.text("cover"),
                fault.text("sidecar")
            ));
        }
    }

    #[tokio::test]
    async fn an_import_can_be_reviewed_even_if_no_message_can_be_posted() {
        for fault in [Fault::Error, Fault::Panic] {
            let processed = process_with(Faults {
                sidecar: Some(Fault::Error),
                add_message: Some(fault),
                ..Faults::default()
            })
            .await;

            processed.assert_reviewable();
        }
    }

    #[tokio::test]
    async fn a_file_that_replaced_the_bookdrop_file_is_not_trashed() {
        let processed = process_with(Faults {
            book_file: Some(Fault::Error),
            replace_file: true,
            ..Faults::default()
        })
        .await;

        processed.assert_reviewable();
        assert_eq!(processed.stored, ["cover", "sidecar"]);
        assert_eq!(processed.bookdrop_file.as_deref(), Some(&b"new content"[..]));
        processed.assert_only_message(&format!(
            r#""dune.epub" is ready for review, but these could not be stored: book file. {}"#,
            Fault::Error.text("book")
        ));
    }

    #[test]
    fn the_errors_of_missing_parts_are_shortened_as_one_text() {
        let missing = [("book file", Error::Validation("x".repeat(300))), ("cover", Error::Validation("y".repeat(300)))];

        let text = missing_parts_text(&missing);

        // Each error starts with "Validation error: ", which has 18 characters.
        let errors = format!("Validation error: {}; Validation error: {}", "x".repeat(300), "y".repeat(162));
        assert_eq!(errors.len(), 500);
        assert_eq!(text, format!("is ready for review, but these could not be stored: book file, cover. {errors}"));
    }

    // ── image_dimensions: PNG
    // ─────────────────────────────────────────────────

    #[test]
    fn image_dimensions_png() {
        // PNG signature (8 bytes) + fake IHDR length/type (8 bytes) + width (4
        // BE) + height (4 BE)
        let mut data = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]; // PNG sig
        data.extend_from_slice(&[0x00, 0x00, 0x00, 0x0D]); // IHDR length (unused by parser)
        data.extend_from_slice(b"IHDR"); // chunk type (unused by parser)
        data.extend_from_slice(&100u32.to_be_bytes()); // width = 100
        data.extend_from_slice(&200u32.to_be_bytes()); // height = 200
        assert_eq!(image_dimensions(&data), Some((100, 200)));
    }

    #[test]
    fn image_dimensions_truncated_png_returns_none() {
        // PNG magic but only 10 bytes — not enough to read width/height at
        // offset 16–23
        let data = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00];
        assert_eq!(image_dimensions(&data), None);
    }

    // ── image_dimensions: GIF
    // ─────────────────────────────────────────────────

    #[test]
    fn image_dimensions_gif89a() {
        let mut data = b"GIF89a".to_vec();
        data.extend_from_slice(&80u16.to_le_bytes()); // width = 80
        data.extend_from_slice(&60u16.to_le_bytes()); // height = 60
        assert_eq!(image_dimensions(&data), Some((80, 60)));
    }

    // ── image_dimensions: WebP
    // ────────────────────────────────────────────────

    #[test]
    fn image_dimensions_webp_vp8_lossy() {
        // RIFF....WEBPVP8 <4-byte chunk-size> <bitstream-start: 3 bytes> <w+h 2
        // bytes each>
        let mut data = vec![0u8; 30];
        data[0..4].copy_from_slice(b"RIFF");
        data[8..12].copy_from_slice(b"WEBP");
        data[12..16].copy_from_slice(b"VP8 ");
        // Width at [26..28] LE, mask 0x3FFF; height at [28..30] LE, mask 0x3FFF
        let w: u16 = 0x0140; // 320
        let h: u16 = 0x00F0; // 240
        data[26..28].copy_from_slice(&w.to_le_bytes());
        data[28..30].copy_from_slice(&h.to_le_bytes());
        assert_eq!(image_dimensions(&data), Some((320, 240)));
    }

    #[test]
    fn image_dimensions_webp_vp8l_lossless() {
        // Outer WebP guard requires len >= 30; VP8L parser reads at offset
        // 21..25
        let mut data = vec![0u8; 30];
        data[0..4].copy_from_slice(b"RIFF");
        data[8..12].copy_from_slice(b"WEBP");
        data[12..16].copy_from_slice(b"VP8L");
        // Bits at [21..25]: width-1 in low 14 bits, height-1 in next 14 bits
        let w = 100u32;
        let h = 50u32;
        let bits: u32 = (w - 1) | ((h - 1) << 14);
        data[21..25].copy_from_slice(&bits.to_le_bytes());
        assert_eq!(image_dimensions(&data), Some((w, h)));
    }

    // ── image_dimensions: JPEG
    // ────────────────────────────────────────────────

    #[test]
    fn image_dimensions_jpeg_sof0() {
        // Minimal JPEG: SOI marker + SOF0 segment
        let mut data = vec![
            0xFF, 0xD8, // SOI
            0xFF, 0xC0, // SOF0 marker
            0x00, 0x11, // segment length = 17 (unused by parser after marker check)
            0x08, // precision (unused)
        ];
        data.extend_from_slice(&480u16.to_be_bytes()); // height at offset [i+5..i+7]
        data.extend_from_slice(&640u16.to_be_bytes()); // width  at offset [i+7..i+9]
        assert_eq!(image_dimensions(&data), Some((640, 480)));
    }

    // ── image_dimensions: edge cases ─────────────────────────────────────────

    #[test]
    fn image_dimensions_unrecognized_format_returns_none() {
        assert_eq!(image_dimensions(b"this is not an image"), None);
    }

    // ── provider_priority ────────────────────────────────────────────────────

    #[test]
    fn provider_priority_known_names() {
        assert_eq!(provider_priority("Hardcover"), 0);
        assert_eq!(provider_priority("Google Books"), 1);
        assert_eq!(provider_priority("Open Library"), 2);
    }

    #[test]
    fn provider_priority_unknown_name_returns_max() {
        assert_eq!(provider_priority("Some Unknown Provider"), u8::MAX);
    }

    // ── cover_min_side ───────────────────────────────────────────────────────

    #[test]
    fn cover_min_side_returns_smaller_dimension() {
        // Use a PNG header for a 100×200 image
        let mut data = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        data.extend_from_slice(&[0x00; 8]); // padding to reach offset 16
        data.extend_from_slice(&100u32.to_be_bytes()); // width = 100
        data.extend_from_slice(&200u32.to_be_bytes()); // height = 200
        assert_eq!(cover_min_side(&data), 100);
    }

    #[test]
    fn cover_min_side_unknown_format_returns_zero() {
        assert_eq!(cover_min_side(b"garbage"), 0);
    }
}
