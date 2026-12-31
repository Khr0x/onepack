//! Render both variants from the same authenticated catalog snapshot.
use serde_json::json;
use std::fmt::Write;

pub struct File {
    pub filename: String,
    pub sha256: String,
    pub requires_python: Option<String>,
}

pub struct Index {
    pub media_type: &'static str,
    pub body: String,
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn render(doc: serde_json::Value) -> Index {
    Index {
        media_type: "application/vnd.pypi.simple.v1+json",
        body: doc.to_string(),
    }
}

fn html(links: String) -> Index {
    Index {
        media_type: "text/html; charset=utf-8",
        body: format!(
            "<!DOCTYPE html><html><head><title>Simple index</title></head><body>\n{links}</body></html>"
        ),
    }
}

pub fn root(base: &str, names: Vec<String>, json: bool) -> Index {
    if json {
        return render(
            json!({"meta":{"api-version":"1.0"},"projects":names.into_iter().map(|name|json!({"name":name})).collect::<Vec<_>>()}),
        );
    }
    let mut links = String::new();
    let base = escape(base);
    for name in names {
        let name = escape(&name);
        writeln!(links, r#"<a href="{base}/simple/{name}/">{name}</a><br>"#).unwrap();
    }
    html(links)
}

pub fn project(base: &str, name: &str, files: Vec<File>, json: bool) -> Index {
    let url = |file: &File| format!("{base}/packages/{}", file.filename);
    if json {
        let files = files
            .into_iter()
            .map(|f| {
                json!({
                    "filename":f.filename, "url":url(&f),"hashes":{"sha256":f.sha256},
                    "requires-python":f.requires_python,"yanked":false
                })
            })
            .collect::<Vec<_>>();
        return render(json!({"meta":{"api-version":"1.0"},"name":name,"files":files}));
    }
    let mut links = String::new();
    for f in files {
        let attr = f
            .requires_python
            .as_deref()
            .map(|v| format!(r#" data-requires-python="{}""#, escape(v)))
            .unwrap_or_default();
        writeln!(
            links,
            r#"<a href="{}#sha256={}"{}>{}</a><br>"#,
            escape(&url(&f)),
            f.sha256,
            attr,
            escape(&f.filename)
        )
        .unwrap();
    }
    html(links)
}
