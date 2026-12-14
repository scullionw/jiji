use super::*;
use jiji_core::inspect::FileKey;

fn version(path: &str, bytes: impl AsRef<[u8]>) -> Version {
    Version {
        key: FileKey {
            path: path.into(),
            commit_id: "00".repeat(20),
        },
        bytes: bytes.as_ref().to_vec(),
        executable: false,
        editable: false,
        absent: false,
        conflict: false,
    }
}

fn rich(path: &str, source: impl AsRef<[u8]>) -> Rich {
    Rich::read(&version(path, source)).expect("recognized")
}

fn text(path: &str, source: impl AsRef<[u8]>) -> String {
    let Rich::Blocks(blocks) = rich(path, source) else {
        panic!("no blocks")
    };
    blocks
        .rows
        .into_iter()
        .filter_map(|r| match r {
            Row::Text(_, s) => Some(s),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn markup_shows_content_without_scripts_attributes_or_external_resources() {
    assert_eq!(
        text(
            "intro.MD",
            "# Guide\n\n- [x] [Step](file:///private)\n\n~~~\nlet v = 1;\n~~~"
        ),
        "Guide\n•  ☑  Step\nlet v = 1;"
    );
    assert_eq!(
        text(
            "index.html",
            r#"<head><title>Out</title><script>if (a<b)go()</script></head><body><h1>A &amp; B</h1><style>body{}</style><p>from <em>HTML</em></p><img src="https://example.org" alt="Photo"><script>location='/bad'</script></body>"#
        ),
        "A & B\nfrom HTML\nPhoto"
    );
}

#[test]
fn the_html_body_can_implicitly_close_the_head() {
    let head = "<head><title>Hidden <svg></title><meta charset=utf-8><style>body{}</style>";
    for body in ["<body><h1>Hello</h1>", "<p>Hello</p>", "Hello"] {
        assert_eq!(text("intro.html", format!("{head}{body}")), "Hello");
    }
}

#[test]
fn tables_are_flexible_quoted_and_paged() {
    let r = rich("a.csv", "a,b,c,d,e\n\"a,b\",\"one\ntwo\",3\n");
    assert_eq!(r.pages(), 2);
    let Rich::Blocks(b) = r else {
        panic!("no grid")
    };
    assert!(matches!(&b.rows[1],Row::Cells(c) if c==&["a,b","one\ntwo","3"]));
    assert_eq!(rich("a.tsv", "title\tother\n1\t2").columns(), 2);
    let r = rich("a.csv", "a,b\n".repeat(MAX_ROWS + 5));
    assert_eq!(r.len(), MAX_ROWS + 1);
}

#[test]
fn notebook_and_sarif_only_extract_inert_display_fields() {
    let n = text(
        "plot.ipynb",
        r##"{"cells":[{"cell_type":"markdown","source":["# Read this"]},{"cell_type":"code","execution_count":5,"source":["x = 42\n","x"],"outputs":[{"data":{"text/html":"<script>go()</script>","text/plain":["42"]}}]}]}"##,
    );
    assert!(
        n.contains("Read this")
            && n.contains("In [5]")
            && n.contains("x = 42\nx")
            && n.contains("Output\n42")
            && !n.contains("script")
    );
    let s = text(
        "ci.sarif.json",
        r#"{"runs":[{"tool":{"driver":{"name":"checker"}},"results":[{"ruleId":"T123","level":"error","locations":[{"physicalLocation":{"artifactLocation":{"uri":"lib.rs"},"region":{"startLine":7}}}],"message":{"text":"invalid syntax"}}]}]}"#,
    );
    assert!(
        s.contains("checker")
            && s.contains("error   T123")
            && s.contains("lib.rs:7")
            && s.contains("invalid syntax")
    );
}

#[test]
fn xml_and_binary_property_lists_keep_structure() {
    let xml=b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict><key>Languages</key><array><string>Rust</string><integer>2</integer></array></dict></plist>";
    let value = plist::Value::from_reader_xml(&xml[..]).unwrap();
    let mut bin = Vec::new();
    value.to_writer_binary(&mut bin).unwrap();
    let s = text("file.plist", xml);
    assert_eq!(s, text("file.plist", bin));
    assert!(s.contains("Languages   Array\n    [0]   Rust\n    [1]   2"));
}

#[test]
fn pictures_are_bounded_and_do_not_load_references() {
    let Rich::Image(img) = rich(
        "icon.svg",
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="20"><rect width="100" height="20" fill="red"/></svg>"#,
    ) else {
        panic!("no image")
    };
    assert_eq!(&img.as_bytes(0).unwrap()[..4], &[0, 0, 255, 255]);
    for invalid in [
        r#"<svg xmlns="http://www.w3.org/2000/svg"><image href="/tmp/file"/></svg>"#,
        r#"<svg xmlns="http://www.w3.org/2000/svg"><filter/></svg>"#,
        "!",
    ] {
        assert!(matches!(rich("bad.svg", invalid), Rich::Unavailable(_)));
    }
    let mut buf = std::io::Cursor::new(Vec::new());
    image::RgbaImage::new(25, 10)
        .write_to(&mut buf, image::ImageFormat::Png)
        .unwrap();
    assert!(matches!(rich("ok.png", buf.into_inner()), Rich::Image(_)));
    assert!(matches!(rich("bad.png", b"no image"), Rich::Unavailable(_)));
}

#[test]
fn oversized_text_conflicts_and_invalid_formats_have_source_fallbacks() {
    assert!(Rich::read(&version("too.md", "x".repeat(MAX_BYTES + 1))).is_none());
    let mut conflict = version("conflict.md", "<<<<<<<");
    conflict.conflict = true;
    assert!(Rich::read(&conflict).is_none());
    for path in ["bad.ipynb", "bad.sarif", "bad.plist"] {
        assert!(matches!(rich(path, b"<!"), Rich::Unavailable(_)));
    }
    let p = super::super::Preview::build(&version("long.txt", "☀".repeat(4096)));
    assert_eq!(p.len(), 4);
}
