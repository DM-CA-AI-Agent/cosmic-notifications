// Handle break lines, etc. in the future
// Used only in `parse_html` function
fn _prepare_html(text: &str) -> String {
    let text = text
        // handle break lines
        .replace("<br>", "\n")
        .replace("<br/>", "\n")
        .replace("<br />", "\n");

    text.to_owned()
}

/// The styles of one run of text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Format {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub link: bool,
}

/// A run of body text with one style.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub format: Format,
}

impl Format {
    // Sanitize only tags allowed by Freedesktop Notification Specifications
    // https://specifications.freedesktop.org/notification/1.2/markup.html
    // TODO: impl <img> tag handling
    fn with_tag(mut self, tag: &str) -> Self {
        match tag {
            "b" => self.bold = true,
            "i" => self.italic = true,
            "u" => self.underline = true,
            "a" => self.link = true,
            _ => {}
        }
        self
    }
}

pub fn html_to_spans(text: &str) -> Vec<Span> {
    let mut buffer = Vec::new();
    let html = _prepare_html(text);
    let dom = tl::parse(&html, tl::ParserOptions::default());

    if let Ok(vdom) = dom {
        let parser = vdom.parser();
        let mut nodes: Vec<_> = vdom
            .children()
            .iter()
            .rev()
            .map(|handle| (*handle, Format::default()))
            .collect();

        while let Some((handle, format)) = nodes.pop() {
            match handle.get(parser) {
                Some(tl::Node::Tag(tag)) => {
                    let format = format.with_tag(&tag.name().as_utf8_str());
                    nodes.extend(
                        tag.children()
                            .top()
                            .as_slice()
                            .iter()
                            .rev()
                            .map(|child| (*child, format)),
                    );
                }
                Some(tl::Node::Raw(bytes)) => buffer.push(Span {
                    text: bytes.as_utf8_str().into_owned(),
                    format,
                }),
                _ => {}
            }
        }
    }

    buffer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_tags_combine_and_breaks_become_newlines() {
        let spans = html_to_spans("a<br/><b>bold <i>both</i></b><script>x</script>");
        let text: String = spans.iter().map(|span| span.text.as_str()).collect();
        assert_eq!(text, "a\nbold bothx");
        let both = spans.iter().find(|span| span.text == "both").unwrap();
        assert!(both.format.bold && both.format.italic && !both.format.link);
    }
}
