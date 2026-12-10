use base64::{Engine as _, engine::general_purpose::STANDARD};
use leptos::prelude::on_cleanup;
use web_sys::{Blob, BlobPropertyBag, Url};

/// Keep image bytes out of the URL that WebKit reparses when hit-testing.
pub(crate) fn image_source(data: &str, media_type: &str) -> Result<String, &'static str> {
    let bytes = STANDARD.decode(data).map_err(|_| "Invalid image data")?;
    let parts = js_sys::Array::of1(&js_sys::Uint8Array::from(bytes.as_slice()));
    let options = BlobPropertyBag::new();
    options.set_type(media_type);
    let blob = Blob::new_with_u8_array_sequence_and_options(&parts, &options)
        .map_err(|_| "Could not create image resource")?;
    let source =
        Url::create_object_url_with_blob(&blob).map_err(|_| "Could not create image URL")?;
    let owned_source = source.clone();
    on_cleanup(move || {
        if Url::revoke_object_url(&owned_source).is_err() {
            log::error!("Could not release chat image URL");
        }
    });
    Ok(source)
}
