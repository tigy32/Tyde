use std::collections::HashSet;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use base64::Engine;
use protocol::{ChatEvent, INLINE_CHAT_IMAGE_SCHEME, ImageData, InlineChatImage, MessageSender};
use pulldown_cmark::{Event, Options, Parser, Tag};

const MAX_IMAGES: usize = 4;
const TOTAL_IMAGE_BYTES: usize = 4 * 1024 * 1024;

pub(super) async fn snapshot(event: &mut ChatEvent, workspace_roots: &[String]) {
    let message = match event {
        ChatEvent::MessageAdded(message) => message,
        ChatEvent::StreamEnd(end) => &mut end.message,
        _ => return,
    };
    if !matches!(message.sender, MessageSender::Assistant { .. })
        || !message.content.contains(INLINE_CHAT_IMAGE_SCHEME)
    {
        return;
    }

    let mut seen = HashSet::new();
    let destinations: Vec<String> = Parser::new_ext(
        &message.content,
        Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TABLES
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_MATH,
    )
    .filter_map(|event| match event {
        Event::Start(Tag::Image { dest_url, .. })
            if dest_url.starts_with(INLINE_CHAT_IMAGE_SCHEME) =>
        {
            Some(dest_url.into_string())
        }
        _ => None,
    })
    .filter(|destination| seen.insert(destination.clone()))
    .collect();
    if destinations.is_empty() {
        return;
    }

    let workspace = workspace_roots.first().map(PathBuf::from);
    let pending = destinations.clone();
    message.inline_images = match tokio::task::spawn_blocking(move || {
        let mut remaining = TOTAL_IMAGE_BYTES;
        destinations
            .into_iter()
            .enumerate()
            .map(|(index, destination)| {
                let result = if index < MAX_IMAGES {
                    let path = &destination[INLINE_CHAT_IMAGE_SCHEME.len()..];
                    read_image(workspace.as_deref(), path, &mut remaining)
                } else {
                    Err("A reply can embed up to four distinct images".to_owned())
                };
                InlineChatImage {
                    destination,
                    result,
                }
            })
            .collect()
    })
    .await
    {
        Ok(images) => images,
        Err(error) => {
            tracing::error!(%error, "Inline image snapshot worker failed");
            pending
                .into_iter()
                .map(|destination| InlineChatImage {
                    destination,
                    result: Err("Tyde could not prepare the image".to_owned()),
                })
                .collect()
        }
    };
}

fn read_image(root: Option<&Path>, path: &str, remaining: &mut usize) -> Result<ImageData, String> {
    let path =
        crate::project_stream::percent_decode_path(path).ok_or("Invalid image path encoding")?;
    let relative = Path::new(&path);
    if path.contains(['\\', ':'])
        || !relative
            .components()
            .any(|component| matches!(component, Component::Normal(_)))
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
    {
        return Err("Use a path inside the agent's workspace".to_owned());
    }
    let relative: PathBuf = relative
        .components()
        .filter_map(|part| match part {
            Component::Normal(value) => Some(value),
            _ => None,
        })
        .collect();
    let root = root
        .filter(|path| path.is_absolute())
        .ok_or("No workspace is available")?;
    let root = root
        .canonicalize()
        .map_err(|_| "Could not open the workspace")?;
    let file = crate::paths::open_regular_file_beneath(&root, &relative)
        .map_err(|_| "Could not open a regular image file inside the workspace")?;
    let mut bytes = Vec::new();
    file.take(*remaining as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read the image")?;
    if bytes.len() > *remaining {
        return Err("Reply images exceed the 4 MiB limit".to_owned());
    }
    let media_type = match crate::project_stream::sniff_binary_mime(&bytes) {
        Some(mime @ ("image/png" | "image/jpeg" | "image/gif" | "image/webp")) => mime,
        _ => return Err("Use a PNG, JPEG, GIF, or WebP image".to_owned()),
    };
    *remaining -= bytes.len();
    Ok(ImageData {
        media_type: media_type.to_owned(),
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}
