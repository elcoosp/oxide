//! Naive minifier (documented substitution for Rolldown/Lightning CSS minify, D3):
//! strips `//` and `/* */` comments (string- and template-aware, including nested
//! `${}` interpolations) and collapses blank lines outside string/template
//! literals. Real minification slots in behind the same call site.

/// Strip comments + collapse blank lines. Deterministic; comments inside
/// string/template literals are preserved verbatim.
pub fn minify(src: &str) -> String {
    // mode stack: base Code; strings/templates push, `${` inside a template pushes
    // an Expr(brace-depth) frame that returns to the template on the matching `}`.
    #[derive(Clone, Copy, PartialEq)]
    enum M {
        Code,
        Expr(u32),
        Str(u8),
        Tmpl,
    }

    let bytes = src.as_bytes();
    let byte_len = bytes.len();
    let mut out: Vec<u8> = Vec::with_capacity(byte_len);
    let mut stack: Vec<M> = vec![M::Code];
    let mut line: Vec<u8> = Vec::new(); // current output line (comment-stripped)

    let flush_line = |out: &mut Vec<u8>, line: &mut Vec<u8>, keep_newline: bool| {
        while matches!(line.last(), Some(b' ' | b'\t')) {
            line.pop();
        }
        if !line.is_empty() {
            out.extend_from_slice(line);
            if keep_newline {
                out.push(b'\n');
            }
        }
        line.clear();
    };

    let mut i = 0usize;
    while i < byte_len {
        let c = bytes[i];
        if c == b'\n' {
            let in_lit = matches!(stack.last(), Some(M::Str(_) | M::Tmpl));
            if in_lit {
                // newline inside a string/template literal is literal content
                line.push(c);
            } else {
                flush_line(&mut out, &mut line, true); // blank lines collapse away
            }
            i += 1;
            continue;
        }
        let cur = stack[stack.len() - 1];
        match cur {
            M::Str(q) => {
                line.push(c);
                if c == b'\\' && i + 1 < byte_len {
                    line.push(bytes[i + 1]);
                    i += 2;
                    continue;
                }
                i += 1;
                if c == q {
                    stack.pop();
                }
            }
            M::Tmpl => {
                if c == b'\\' && i + 1 < byte_len {
                    line.push(c);
                    line.push(bytes[i + 1]);
                    i += 2;
                    continue;
                }
                if c == b'`' {
                    line.push(c);
                    i += 1;
                    stack.pop();
                    continue;
                }
                if c == b'$' && i + 1 < byte_len && bytes[i + 1] == b'{' {
                    line.push(c);
                    line.push(bytes[i + 1]);
                    i += 2;
                    stack.push(M::Expr(0));
                    continue;
                }
                line.push(c);
                i += 1;
            }
            M::Expr(d) => {
                if c == b'}' && d == 0 {
                    line.push(c);
                    i += 1;
                    stack.pop();
                    continue;
                }
                let top = stack.len() - 1;
                match c {
                    b'{' => {
                        stack[top] = M::Expr(d + 1);
                        line.push(c);
                        i += 1;
                    }
                    b'}' => {
                        stack[top] = M::Expr(d - 1);
                        line.push(c);
                        i += 1;
                    }
                    b'"' | b'\'' => {
                        line.push(c);
                        i += 1;
                        stack.push(M::Str(c));
                    }
                    b'`' => {
                        line.push(c);
                        i += 1;
                        stack.push(M::Tmpl);
                    }
                    b'/' if i + 1 < byte_len && bytes[i + 1] == b'/' => {
                        while i < byte_len && bytes[i] != b'\n' {
                            i += 1;
                        }
                    }
                    b'/' if i + 1 < byte_len && bytes[i + 1] == b'*' => {
                        i += 2;
                        while i + 1 < byte_len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                            i += 1;
                        }
                        i = (i + 2).min(byte_len);
                        line.push(b' '); // keep token separation
                    }
                    _ => {
                        line.push(c);
                        i += 1;
                    }
                }
            }
            M::Code => {
                match c {
                    b'"' | b'\'' => {
                        line.push(c);
                        i += 1;
                        stack.push(M::Str(c));
                    }
                    b'`' => {
                        line.push(c);
                        i += 1;
                        stack.push(M::Tmpl);
                    }
                    b'/' if i + 1 < byte_len && bytes[i + 1] == b'/' => {
                        while i < byte_len && bytes[i] != b'\n' {
                            i += 1;
                        }
                    }
                    b'/' if i + 1 < byte_len && bytes[i + 1] == b'*' => {
                        i += 2;
                        while i + 1 < byte_len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                            i += 1;
                        }
                        i = (i + 2).min(byte_len);
                        line.push(b' '); // keep token separation
                    }
                    _ => {
                        line.push(c);
                        i += 1;
                    }
                }
            }
        }
    }
    flush_line(&mut out, &mut line, false);
    // Unreachable by construction — the pass copies the input's own
    // bytes (a valid UTF-8 `&str`) and inserts ASCII structure, so the
    // output is UTF-8 too. A silent empty minified bundle would be the
    // worst failure mode, so degrade to the source loudly instead.
    if let Ok(minified) = String::from_utf8(out) {
        minified
    } else {
        tracing::warn!("the JS minifier produced invalid UTF-8; serving the unminified source");
        src.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::minify;

    #[test]
    fn strips_comments_and_blank_lines_but_keeps_literals() {
        let src = "// header\nconst url = \"http://example.com\"; // trailing\n\n/* block\n   span */\nconst tpl = `line1\n\nline2`;\nconst x = 1;\n";
        let out = minify(src);
        assert_eq!(
            out,
            "const url = \"http://example.com\";\nconst tpl = `line1\n\nline2`;\nconst x = 1;\n"
        );
    }
}
