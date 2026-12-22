//! Zero-dependency auto-escaping HTML and inline SVG writer.

pub(super) struct HtmlWriter {
    buf: String,
}

impl HtmlWriter {
    pub(super) fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: String::with_capacity(capacity),
        }
    }

    pub(super) fn finish(self) -> String {
        self.buf
    }

    pub(super) fn el(&mut self, tag: &str, attrs: &[(&str, &str)], body: impl FnOnce(&mut Self)) {
        self.open_tag(tag, attrs);
        body(self);
        self.close_tag(tag);
    }

    pub(super) fn el_opt(
        &mut self,
        tag: &str,
        attrs: &[(&str, Option<&str>)],
        body: impl FnOnce(&mut Self),
    ) {
        self.open_tag_opt(tag, attrs);
        body(self);
        self.close_tag(tag);
    }

    pub(super) fn text_el(&mut self, tag: &str, attrs: &[(&str, &str)], text: &str) {
        self.open_tag(tag, attrs);
        self.text(text);
        self.close_tag(tag);
    }

    pub(super) fn text_el_opt(&mut self, tag: &str, attrs: &[(&str, Option<&str>)], text: &str) {
        self.open_tag_opt(tag, attrs);
        self.text(text);
        self.close_tag(tag);
    }

    pub(super) fn leaf_el(&mut self, tag: &str, attrs: &[(&str, &str)]) {
        self.open_tag(tag, attrs);
        self.close_tag(tag);
    }

    pub(super) fn text(&mut self, text: &str) {
        write_escaped(&mut self.buf, text);
    }

    fn open_tag(&mut self, tag: &str, attrs: &[(&str, &str)]) {
        self.buf.push('<');
        self.buf.push_str(tag);
        for &(key, value) in attrs {
            self.write_attr(key, value);
        }
        self.buf.push('>');
    }

    fn open_tag_opt(&mut self, tag: &str, attrs: &[(&str, Option<&str>)]) {
        self.buf.push('<');
        self.buf.push_str(tag);
        for &(key, value) in attrs {
            if let Some(v) = value {
                self.write_attr(key, v);
            }
        }
        self.buf.push('>');
    }

    fn write_attr(&mut self, key: &str, value: &str) {
        self.buf.push(' ');
        self.buf.push_str(key);
        self.buf.push_str("=\"");
        write_escaped(&mut self.buf, value);
        self.buf.push('"');
    }

    fn close_tag(&mut self, tag: &str) {
        self.buf.push_str("</");
        self.buf.push_str(tag);
        self.buf.push('>');
    }
}

pub(super) fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    write_escaped(&mut out, input);
    out
}

fn write_escaped(out: &mut String, input: &str) {
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
}
