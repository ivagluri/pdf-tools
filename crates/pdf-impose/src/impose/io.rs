//! Document I/O operations for imposition

use super::{PageSource, impose_page_source};
use crate::options::ImpositionOptions;
use crate::types::{ImposeError, Result, SplitMode};
use lopdf::Document;
use std::path::{Path, PathBuf};

/// Load a single PDF document
pub async fn load_pdf(path: impl AsRef<Path>) -> Result<Document> {
    let path = path.as_ref().to_owned();
    let bytes = tokio::fs::read(&path).await?;
    let doc = tokio::task::spawn_blocking(move || Document::load_mem(&bytes)).await??;
    Ok(doc)
}

/// Load multiple PDF documents concurrently
pub async fn load_multiple_pdfs(paths: &[impl AsRef<Path>]) -> Result<Vec<Document>> {
    let mut set = tokio::task::JoinSet::new();
    for (i, path) in paths.iter().enumerate() {
        let path = path.as_ref().to_owned();
        set.spawn(async move {
            let bytes = tokio::fs::read(&path).await?;
            let doc = tokio::task::spawn_blocking(move || Document::load_mem(&bytes)).await??;
            Ok::<_, crate::types::ImposeError>((i, doc))
        });
    }
    let mut results: Vec<(usize, Document)> = Vec::with_capacity(paths.len());
    while let Some(result) = set.join_next().await {
        results.push(result??);
    }
    // Restore original order
    results.sort_by_key(|(i, _)| *i);
    Ok(results.into_iter().map(|(_, doc)| doc).collect())
}

/// Save the imposed document
pub async fn save_pdf(mut doc: Document, path: impl AsRef<Path>) -> Result<()> {
    let path = path.as_ref().to_owned();
    let bytes = tokio::task::spawn_blocking(move || {
        let mut writer = Vec::new();
        doc.save_to(&mut writer)?;
        Ok::<_, crate::types::ImposeError>(writer)
    })
    .await??;
    tokio::fs::write(&path, bytes).await?;
    Ok(())
}

/// Impose and save output, honoring supported split settings.
pub async fn impose_and_save(
    documents: Vec<Document>,
    options: &ImpositionOptions,
    path: impl AsRef<Path>,
) -> Result<Vec<PathBuf>> {
    let path = path.as_ref().to_owned();

    match options.split_mode {
        SplitMode::BySignatures(signatures_per_file) if options.binding_type.uses_signatures() => {
            save_split_by_signatures(documents, options, path, signatures_per_file).await
        }
        _ => {
            let imposed = super::impose(documents, options).await?;
            save_pdf(imposed, &path).await?;
            Ok(vec![path])
        }
    }
}

async fn save_split_by_signatures(
    documents: Vec<Document>,
    options: &ImpositionOptions,
    base_path: PathBuf,
    signatures_per_file: usize,
) -> Result<Vec<PathBuf>> {
    if signatures_per_file == 0 {
        return Err(ImposeError::Config(
            "Signatures per file must be at least 1".to_string(),
        ));
    }

    let total_source_pages: usize = documents.iter().map(|doc| doc.get_pages().len()).sum();
    if total_source_pages == 0 {
        return Err(ImposeError::NoPages);
    }

    let pages_per_chunk = options.pages_per_signature() * signatures_per_file;
    let front_flyleaf_pages = options.front_flyleaves * 2;
    let back_flyleaf_pages = options.back_flyleaves * 2;
    let total_virtual_pages = total_source_pages + front_flyleaf_pages + back_flyleaf_pages;
    let total_chunks = total_virtual_pages.div_ceil(pages_per_chunk);
    let mut saved_paths = Vec::with_capacity(total_chunks);

    for chunk_index in 0..total_chunks {
        let chunk_start = chunk_index * pages_per_chunk;
        let chunk_end = ((chunk_index + 1) * pages_per_chunk).min(total_virtual_pages);

        let front_flyleaf_pages_in_chunk = overlap_len(chunk_start, chunk_end, 0, front_flyleaf_pages);
        let source_start = front_flyleaf_pages;
        let source_end = front_flyleaf_pages + total_source_pages;
        let source_pages_in_chunk = overlap_len(chunk_start, chunk_end, source_start, source_end);
        let source_page_offset = chunk_start.saturating_sub(front_flyleaf_pages);
        let back_flyleaf_pages_in_chunk =
            overlap_len(chunk_start, chunk_end, source_end, total_virtual_pages);

        let front_flyleaves = front_flyleaf_pages_in_chunk / 2;
        let back_flyleaves = back_flyleaf_pages_in_chunk / 2;

        let page_source = PageSource::with_source_page_range(
            documents.clone(),
            front_flyleaves,
            back_flyleaves,
            source_page_offset,
            source_pages_in_chunk,
        )?;
        let mut chunk_options = options.clone();
        chunk_options.page_number_start += chunk_start;
        let imposed = tokio::task::spawn_blocking(move || {
            chunk_options.validate()?;
            impose_page_source(&page_source, &chunk_options)
        })
        .await??;

        let chunk_path = if total_chunks == 1 {
            base_path.clone()
        } else {
            make_split_output_path(&base_path, chunk_index + 1, total_chunks)
        };
        save_pdf(imposed, &chunk_path).await?;
        saved_paths.push(chunk_path);
    }

    Ok(saved_paths)
}

fn overlap_len(range_start: usize, range_end: usize, section_start: usize, section_end: usize) -> usize {
    range_end.min(section_end).saturating_sub(range_start.max(section_start))
}

fn make_split_output_path(base_path: &Path, index: usize, total: usize) -> PathBuf {
    let parent = base_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let stem = base_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("output");
    let ext = base_path.extension().and_then(|s| s.to_str()).unwrap_or("pdf");
    let width = total.max(1).to_string().len();
    parent.join(format!("{stem}-part-{index:0width$}.{ext}"))
}
