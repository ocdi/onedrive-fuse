use anyhow::Result;
use std::io::{Cursor, Write};

pub fn package(main_part: &str, text: &str, application: &str) -> Result<Vec<u8>> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let metadata = format!("<Application>{application}</Application>");
    for (name, data) in [
        ("[Content_Types].xml", "<Types/>"),
        ("_rels/.rels", "<Relationships/>"),
        (main_part, text),
        ("docProps/app.xml", metadata.as_str()),
        ("media/image.png", "image payload"),
    ] {
        let method = if name == "docProps/app.xml" {
            zip::CompressionMethod::Deflated
        } else {
            zip::CompressionMethod::Stored
        };
        zip.start_file(
            name,
            zip::write::SimpleFileOptions::default().compression_method(method),
        )?;
        zip.write_all(data.as_bytes())?;
    }
    Ok(zip.finish()?.into_inner())
}
