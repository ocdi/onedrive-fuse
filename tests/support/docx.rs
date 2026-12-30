use anyhow::Result;
use std::io::{Cursor, Write};

pub fn docx(text: &str) -> Result<Vec<u8>> {
    docx_from(text, "ONLYOFFICE/10")
}

pub fn docx_from(text: &str, application: &str) -> Result<Vec<u8>> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let metadata = format!("<Application>{application}</Application>");
    for (name, data) in [
        ("[Content_Types].xml", "<Types/>"),
        ("_rels/.rels", "<Relationships/>"),
        ("word/document.xml", text),
        ("docProps/app.xml", metadata.as_str()),
        ("word/media/image.png", "image payload"),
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
