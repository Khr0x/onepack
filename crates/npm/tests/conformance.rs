use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::{Compression, write::GzEncoder};
use onepack_npm::*;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

#[test]
fn npm_identity_and_tags() {
    assert!(valid_name(&"a".repeat(214)));
    assert!(!valid_name(&"a".repeat(215)));
    for good in ["a", "@acme/widgets", "post-css", "a.b_c"] {
        assert!(valid_name(good));
    }
    for bad in [
        "A",
        "@Org/x",
        "@org/_x",
        "_pkg",
        ".file",
        "a/b",
        "a b",
        "@a/b/c",
        "@/name",
        "@org/",
        "../x",
        "node_modules",
        "favicon.ico",
        "%40a%2fb",
    ] {
        assert!(!valid_name(bad), "{bad}");
    }
    assert_eq!(
        version_key("1.2.3-Beta.1+build.5").as_deref(),
        Some("1.2.3-Beta.1")
    );
    for bad in [
        "1", "1.2", "1.02.3", "v1.2.3", "1.2.3.4", "1.0.0-01", "latest",
    ] {
        assert!(version_key(bad).is_none());
    }
    for invalid in [
        "1.2.3", "1.x", "v1", "1", "*", "x", ">=1", "^1.3.0", "", "../next",
    ] {
        assert!(!valid_tag(invalid), "{invalid}");
    }
    for good in ["latest", "next", "beta.1", "canary"] {
        assert!(valid_tag(good), "{good}");
    }
}
fn limits() -> Inspection {
    Inspection {
        max_bytes: 512 << 20,
        max_entries: 50000,
        deadline: Instant::now() + Duration::from_secs(30),
    }
}
fn package(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
    let mut tar = tar::Builder::new(GzEncoder::new(vec![], Compression::fast()));
    for (path, kind, body) in entries {
        let mut h = tar::Header::new_gnu();
        h.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
        h.set_entry_type(tar::EntryType::new(*kind));
        h.set_mode(0o644);
        h.set_size(body.len() as u64);
        h.set_cksum();
        tar.append(&h, *body).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}
const PATH: &str = "package/package.json";
const JSON:&[u8]=br#"{"name":"a","version":"1.2.3","scripts":{"install":"never"},"dist":{"tarball":"not authoritative"}}"#;

#[test]
fn paths_types_and_collisions() {
    for bad in [
        "package/../x",
        "/package/a",
        "x",
        "package/CON.txt",
        "package/LPT3",
        "package/a:b",
        "package/a.",
        "package/dir /x",
        "package/a\\b",
        "package/b\n",
        "package//b",
        "package/PACKAGE.JSON",
    ] {
        let tar = package(&[(PATH, b'0', JSON), (bad, b'0', b"")]);
        assert!(
            matches!(inspect(&tar[..], "a", "1.2.3", limits()), Err(Error::Path)),
            "{bad}"
        );
    }
    for kind in b"12346S?" {
        let tar = package(&[(PATH, b'0', JSON), ("package/x", *kind, b"")]);
        assert!(inspect(&tar[..], "a", "1.2.3", limits()).is_err(), "{kind}");
    }
}

#[test]
fn manifest_gzip_and_expansion_limits() {
    let tar = package(&[(PATH, b'0', JSON)]);
    let row = inspect(&tar[..], "a", "1.2.3", limits()).unwrap();
    assert!(!row.metadata.contains("never") && !row.metadata.contains("not authoritative"));
    for (id, ver) in [("b", "1.2.3"), ("a", "1.0.0")] {
        assert!(inspect(&tar[..], id, ver, limits()).is_err());
    }
    let bad_depth = format!(
        r#"{{"name":"a","version":"1.2.3","deep":{}0{}}}"#,
        "[".repeat(65),
        "]".repeat(65)
    );
    for bad in [
        tar[..tar.len() - 1].to_vec(),
        [&tar[..], &tar[..]].concat(),
        package(&[]),
        package(&[(PATH, b'0', b"{")]),
        package(&[(PATH, b'0', bad_depth.as_bytes())]),
        package(&[(PATH, b'0', &vec![b' '; (1 << 20) + 1])]),
    ] {
        assert!(inspect(&bad[..], "a", "1.2.3", limits()).is_err());
    }
    let large = package(&[
        (PATH, b'0', JSON),
        ("package/data", b'0', &vec![0; 2 << 20]),
    ]);
    for config in [
        Inspection {
            max_bytes: 1 << 20,
            ..limits()
        },
        Inspection {
            max_entries: 1,
            ..limits()
        },
        Inspection {
            deadline: Instant::now(),
            ..limits()
        },
    ] {
        assert!(matches!(
            inspect(&large[..], "a", "1.2.3", config),
            Err(Error::Limit)
        ));
    }
}

#[test]
fn real_entry_budget() {
    let names: Vec<_> = (0..50000).map(|i| format!("package/f{i}")).collect();
    let mut entries = vec![(PATH, b'0', JSON)];
    entries.extend(names.iter().map(|s| (s.as_str(), b'0', &b""[..])));
    let tar = package(&entries);
    assert!(matches!(
        inspect(&tar[..], "a", "1.2.3", limits()),
        Err(Error::Limit)
    ));
}

#[test]
fn streamed_document_rejects_duplicate_or_malformed_payloads() {
    let data = vec![5; 2 << 20];
    let original = json!({"name":"a","versions":{"1.2.3":{"name":"a","version":"1.2.3"}},
        "_attachments":{"a-1.2.3.tgz":{"data":STANDARD.encode(&data),"length":data.len(),"content_type":"application/octet-stream"}}});
    let parse = |doc: &Value, max| {
        let mut out = vec![];
        let publication = decode(
            doc.to_string().as_bytes(),
            "a",
            max,
            limits().deadline,
            |c| {
                out.extend_from_slice(c);
                Ok(())
            },
        )?;
        assert_eq!(out, data);
        Ok::<_, Error>(publication)
    };
    assert_eq!(
        parse(&original, data.len() as u64).unwrap().version,
        "1.2.3"
    );
    assert!(matches!(parse(&original, 1024), Err(Error::TooLarge)));
    for (path, val) in [
        ("/_attachments/a-1.2.3.tgz/data", json!("!")),
        ("/_attachments/a-1.2.3.tgz/length", json!(42)),
        ("/name", json!("b")),
        ("/versions/1.2.3/version", json!("2.0.0")),
    ] {
        let mut doc = original.clone();
        *doc.pointer_mut(path).unwrap() = val;
        assert!(parse(&doc, 4 << 20).is_err());
    }
    for field in ["versions", "_attachments"] {
        let mut doc = original.clone();
        doc[field]["extra"] = json!({});
        assert!(parse(&doc, 4 << 20).is_err());
    }
}

#[test]
fn long_paths_and_duplicate_manifest_fields() {
    let mut tar = tar::Builder::new(GzEncoder::new(vec![], Compression::fast()));
    let mut h = tar::Header::new_gnu();
    h.set_size(JSON.len() as u64);
    h.set_mode(0o644);
    tar.append_data(&mut h, PATH, JSON).unwrap();
    h.set_size(0);
    tar.append_data(&mut h, format!("package/{}", "a".repeat(150)), &b""[..])
        .unwrap();
    tar.append_pax_extensions([("path", &b"package/extra"[..])])
        .unwrap();
    tar.append_data(&mut h, "package/placeholder", &b""[..])
        .unwrap();
    let data = tar.into_inner().unwrap().finish().unwrap();
    inspect(&data[..], "a", "1.2.3", limits()).unwrap();
    let duplicate = package(&[(PATH, b'0', br#"{"name":"b","name":"a","version":"1.2.3"}"#)]);
    assert!(inspect(&duplicate[..], "a", "1.2.3", limits()).is_err());
}
