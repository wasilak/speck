//! `-o plain|json|yaml`: machine-readable output for the reporting commands.
//! In json/yaml mode stdout holds only the document; warnings go to stderr.

use serde::Serialize;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Output {
    #[default]
    Plain,
    Json,
    Yaml,
}

impl Output {
    pub fn is_plain(self) -> bool {
        self == Output::Plain
    }

    /// `-j/--json` (kept from before `-o`) as an alias for `-o json`.
    pub fn or_json(self, json: bool) -> Self {
        if json { Output::Json } else { self }
    }
}

/// The document as JSON or YAML text, with a trailing newline.
pub fn render<T: Serialize>(format: Output, value: &T) -> anyhow::Result<String> {
    Ok(match format {
        Output::Json | Output::Plain => serde_json::to_string_pretty(value)? + "\n",
        Output::Yaml => serde_yaml::to_string(value)?,
    })
}

/// Print `value` in `format`, which must not be `Plain`.
pub fn emit<T: Serialize>(format: Output, value: &T) -> anyhow::Result<()> {
    debug_assert!(!format.is_plain());
    print!("{}", render(format, value)?);
    Ok(())
}

/// Render cells using their plain widths before applying terminal styles.
pub fn table<const N: usize>(
    header: &[&str; N],
    rows: &[[String; N]],
    status_column: usize,
    separator: &str,
    color: bool,
) -> String {
    use crate::theme;

    let widths: [usize; N] = std::array::from_fn(|i| {
        rows.iter()
            .map(|r| r[i].width())
            .chain([header[i].width()])
            .max()
            .unwrap_or(0)
    });
    let render_row = |cells: &[&str; N], heading: bool| {
        let mut line = String::new();
        for (i, cell) in cells.iter().enumerate() {
            if heading {
                line.push_str(&theme::paint(cell, theme::CYAN, color));
            } else if i == status_column {
                line.push_str(&theme::style_status(cell, color));
            } else {
                line.push_str(cell);
            }
            if i + 1 < N {
                line.push_str(&" ".repeat(widths[i].saturating_sub(cell.width())));
                line.push_str(separator);
            }
        }
        line.truncate(line.trim_end().len());
        line.push('\n');
        line
    };
    let mut out = render_row(header, true);
    for row in rows {
        out.push_str(&render_row(
            &std::array::from_fn(|i| row[i].as_str()),
            false,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize)]
    struct Doc {
        name: &'static str,
        cpus: u64,
    }

    #[test]
    fn json_and_yaml_carry_the_same_document() {
        let doc = Doc {
            name: "work",
            cpus: 2,
        };
        let json: serde_json::Value =
            serde_json::from_str(&render(Output::Json, &doc).unwrap()).unwrap();
        let yaml: serde_json::Value =
            serde_yaml::from_str(&render(Output::Yaml, &doc).unwrap()).unwrap();
        assert_eq!(json, yaml);
        assert_eq!(json["cpus"], 2);
    }

    #[test]
    fn table_aligns_wide_and_combining_characters() {
        let rows = [
            ["界".to_owned(), "running".to_owned()],
            ["e\u{301}".to_owned(), "stopped".to_owned()],
            ["ab".to_owned(), "running".to_owned()],
        ];
        let expected = "X   STATUS\n界  running\ne\u{301}   stopped\nab  running\n";
        let plain = table(&["X", "STATUS"], &rows, 1, "  ", false);
        assert_eq!(plain, expected);
        let styled = table(&["X", "STATUS"], &rows, 1, "  ", true);
        assert_eq!(anstream::adapter::strip_str(&styled).to_string(), expected);
    }

    #[test]
    fn json_flag_is_an_alias() {
        assert_eq!(Output::Plain.or_json(true), Output::Json);
        assert_eq!(Output::Yaml.or_json(false), Output::Yaml);
    }
}
