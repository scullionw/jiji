use std::io::Cursor;

use serde_json::Value;

use super::{markup, Blocks, Row, Style, MAX_BLOCK, MAX_BYTES};

pub(super) fn csv(out: &mut Blocks, text: &str, delimiter: u8) -> Option<()> {
    const MAX_CELLS: usize = 100_000;
    const MAX_COLUMNS: usize = 128;
    let mut cells = 0;
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .delimiter(delimiter)
        .flexible(true)
        .from_reader(text.as_bytes());
    for record in reader.records() {
        let record = record.ok()?;
        cells += record.len();
        if out.full() || cells > MAX_CELLS || record.len() > MAX_COLUMNS {
            out.truncated = true;
            break;
        }
        out.columns = out.columns.max(record.len());
        out.rows.push(Row::Cells(
            record
                .iter()
                .map(|cell| {
                    if cell.len() > MAX_BLOCK {
                        out.truncated = true;
                        format!("{}…", &cell[..cell.floor_char_boundary(MAX_BLOCK)])
                    } else {
                        cell.to_owned()
                    }
                })
                .collect(),
        ));
    }
    Some(())
}

fn multiline(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
        _ => String::new(),
    }
}

pub(super) fn notebook(out: &mut Blocks, text: &str) -> Option<()> {
    let doc: Value = serde_json::from_str(text).ok()?;
    for (n, cell) in doc.get("cells")?.as_array()?.iter().enumerate() {
        if out.full() {
            out.truncated = true;
            break;
        }
        let source = multiline(&cell["source"]);
        match cell["cell_type"].as_str()? {
            "markdown" => markup::markdown(out, &source),
            kind => {
                let count = cell["execution_count"]
                    .as_u64()
                    .map_or_else(|| "–".into(), |v| v.to_string());
                let label = if kind == "code" {
                    format!("Cell {}   ·   In [{count}]", n + 1)
                } else {
                    format!("Cell {}   ·   {kind}", n + 1)
                };
                out.push(Style::Meta, &label);
                out.push(Style::Code, &source);
                for output in cell
                    .get("outputs")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if out.full() {
                        out.truncated = true;
                        break;
                    }
                    if let Some(error) = output.get("evalue").and_then(Value::as_str) {
                        out.push(Style::Error, error);
                        continue;
                    }
                    let value = output.get("text").unwrap_or(&output["data"]["text/plain"]);
                    let text = multiline(value);
                    if text.is_empty() {
                        out.push(Style::Meta, "Output omitted · No plain text");
                    } else {
                        out.push(Style::Meta, "Output");
                        out.push(Style::Quote, &text);
                    }
                }
            }
        }
    }
    Some(())
}

pub(super) fn sarif(out: &mut Blocks, text: &str) -> Option<()> {
    let doc: Value = serde_json::from_str(text).ok()?;
    for run in doc.get("runs")?.as_array()? {
        let tool = run
            .pointer("/tool/driver/name")
            .and_then(Value::as_str)
            .unwrap_or("Results");
        let results = run
            .get("results")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        out.push(
            Style::Heading,
            &format!("{tool} · {} findings", results.len()),
        );
        for result in results {
            if out.full() {
                out.truncated = true;
                break;
            }
            let severity = result["level"].as_str().unwrap_or("warning");
            let style = match severity {
                "error" => Style::Error,
                "warning" => Style::Warning,
                _ => Style::Meta,
            };
            let id = result["ruleId"].as_str().unwrap_or("");
            out.push(style, &format!("{severity}   {id}"));
            if let Some(loc) = result.pointer("/locations/0/physicalLocation") {
                let uri = loc
                    .pointer("/artifactLocation/uri")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let line = loc
                    .pointer("/region/startLine")
                    .and_then(Value::as_u64)
                    .map(|n| format!(":{n}"))
                    .unwrap_or_default();
                out.push(Style::Code, &format!("{uri}{line}"));
            }
            let msg = &result["message"];
            out.push(
                Style::Body,
                msg["text"]
                    .as_str()
                    .or_else(|| msg["markdown"].as_str())
                    .or_else(|| msg["id"].as_str())
                    .unwrap_or("No message"),
            );
        }
    }
    Some(())
}

// One pass over XML or binary plist events. Avoid expanding the entire
// object graph when many binary objects point to the same entry.
pub(super) fn plist(out: &mut Blocks, bytes: &[u8]) -> Option<()> {
    use plist::stream::{Event, Reader};
    enum Container {
        Dictionary(Option<String>),
        Array(usize),
    }
    let mut stack = Vec::new();
    let mut consumed = 0;
    let mut root = false;
    for event in Reader::new(Cursor::new(bytes)) {
        if out.full() || consumed > MAX_BYTES * 2 {
            out.truncated = true;
            break;
        }
        let event = event.ok()?;
        if matches!(event, Event::EndCollection) {
            if matches!(stack.pop()?, Container::Dictionary(Some(_))) {
                return None;
            }
            continue;
        }
        let indent = "  ".repeat(stack.len());
        let label = match stack.last_mut() {
            None => {
                if root {
                    return None;
                }
                root = true;
                String::new()
            }
            Some(Container::Dictionary(key)) => match key.take() {
                Some(name) => format!("{name}   "),
                None => {
                    let Event::String(name) = event else {
                        return None;
                    };
                    consumed += name.len();
                    *key = Some(name.into_owned());
                    continue;
                }
            },
            Some(Container::Array(i)) => {
                let s = format!("[{i}]   ");
                *i += 1;
                s
            }
        };
        let value = match event {
            Event::StartDictionary(_) => {
                stack.push(Container::Dictionary(None));
                "Dictionary".to_owned()
            }
            Event::StartArray(_) => {
                stack.push(Container::Array(0));
                "Array".to_owned()
            }
            Event::Boolean(b) => b.to_string(),
            Event::Data(d) => {
                consumed += d.len();
                format!("Data · {} bytes", d.len())
            }
            Event::Date(d) => d.to_xml_format(),
            Event::Integer(i) => i.to_string(),
            Event::Real(r) => r.to_string(),
            Event::String(s) => s.into_owned(),
            Event::Uid(id) => format!("UID {}", id.get()),
            _ => return None,
        };
        if stack.len() > 64 {
            return None;
        }
        consumed += value.len();
        out.push(Style::Code, &format!("{indent}{label}{value}"));
    }
    (root && (out.truncated || stack.is_empty())).then_some(())
}
