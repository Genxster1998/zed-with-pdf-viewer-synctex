pub(crate) const MAX_COMMANDS: usize = 20_000;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Heading { row: u32, level: u8, title: String },
    Include(String),
}

pub(crate) fn parse_commands(mut text: &str) -> Vec<Command> {
    let mut commands = Vec::new();
    let mut row = 0;
    while let Some(index) = text.find(['%', '\\']) {
        row += text.as_bytes()[..index]
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count() as u32;
        text = &text[index..];
        let rest = if let Some(comment) = text.strip_prefix('%') {
            comment.find('\n').map_or("", |index| &comment[index..])
        } else {
            let command = &text[1..];
            let end = command.bytes().take_while(u8::is_ascii_alphabetic).count();
            if end == 0 {
                command
                    .chars()
                    .next()
                    .map_or("", |character| &command[character.len_utf8()..])
            } else {
                let (name, tail) = command.split_at(end);
                let tail = tail.strip_prefix('*').unwrap_or(tail);
                match name {
                    "input" | "include" | "subfile" => {
                        let (filename, rest) = if let Some(argument) = argument(tail, '{', '}') {
                            argument
                        } else if name == "input" {
                            let trimmed = skip_whitespace(tail);
                            let end = trimmed
                                .find(|character: char| {
                                    character.is_whitespace()
                                        || matches!(character, '%' | '\\' | '{' | '}')
                                })
                                .unwrap_or(trimmed.len());
                            trimmed.split_at(end)
                        } else {
                            ("", tail)
                        };
                        let filename = filename.trim();
                        if !filename.is_empty() && filename.len() <= 1024 {
                            commands.push(Command::Include(filename.to_owned()));
                        }
                        rest
                    }
                    "begin" => {
                        if let Some((name, rest)) = argument(tail, '{', '}')
                            && matches!(
                                name,
                                "verbatim"
                                    | "verbatim*"
                                    | "Verbatim"
                                    | "lstlisting"
                                    | "minted"
                                    | "comment"
                            )
                        {
                            let end = format!("\\end{{{name}}}");
                            rest.find(&end)
                                .map_or("", |index| &rest[index + end.len()..])
                        } else {
                            tail
                        }
                    }
                    "verb" => {
                        if let Some(delimiter) = tail.chars().next()
                            && !delimiter.is_whitespace()
                        {
                            let rest = &tail[delimiter.len_utf8()..];
                            let index = rest.find([delimiter, '\n']).unwrap_or(rest.len());
                            let rest = &rest[index..];
                            rest.strip_prefix(delimiter).unwrap_or(rest)
                        } else {
                            tail
                        }
                    }
                    _ => {
                        let title_argument =
                            argument(tail, '[', ']').map_or(tail, |(_, rest)| rest);
                        if let Some(level) = heading_level(name)
                            && let Some((title, rest)) = argument(title_argument, '{', '}')
                        {
                            let title = title.chars().take(512).collect::<String>();
                            let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
                            if !title.is_empty() {
                                commands.push(Command::Heading { row, level, title });
                            }
                            rest
                        } else {
                            tail
                        }
                    }
                }
            }
        };
        row += text.as_bytes()[..text.len() - rest.len()]
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count() as u32;
        text = rest;
        if commands.len() == MAX_COMMANDS {
            break;
        }
    }
    commands
}

fn skip_whitespace(mut text: &str) -> &str {
    loop {
        text = text.trim_start();
        let Some(comment) = text.strip_prefix('%') else {
            return text;
        };
        text = comment.find('\n').map_or("", |index| &comment[index..]);
    }
}

fn argument(text: &str, opening: char, closing: char) -> Option<(&str, &str)> {
    let text = skip_whitespace(text).strip_prefix(opening)?;
    let mut depth = 1;
    let mut characters = text.char_indices();
    while let Some((index, character)) = characters.next() {
        if character == '\\' {
            characters.next();
        } else if character == '%' {
            for (_, character) in characters.by_ref() {
                if character == '\n' {
                    break;
                }
            }
        } else if character == opening {
            depth += 1;
        } else if character == closing {
            depth -= 1;
            if depth == 0 {
                return Some((&text[..index], &text[index + character.len_utf8()..]));
            }
        }
    }
    None
}

fn heading_level(name: &str) -> Option<u8> {
    [
        "part",
        "chapter",
        "section",
        "subsection",
        "subsubsection",
        "paragraph",
        "subparagraph",
    ]
    .iter()
    .position(|&heading| name == heading)
    .map(|level| level as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_headings_and_includes_in_source_order() {
        let source = r"\chapter{One}
% \section{Ignored}
\input % included from the root
  {chapters/two}
\begin{verbatim}
\section{Ignored}
\end{verbatim}
\section*[{Short}]{A {nested}
title}
\verb|\section{ignored}|\subsection{Last}
\input appendix";
        assert_eq!(
            parse_commands(source),
            vec![
                Command::Heading {
                    row: 0,
                    level: 1,
                    title: "One".into()
                },
                Command::Include("chapters/two".into()),
                Command::Heading {
                    row: 7,
                    level: 2,
                    title: "A {nested} title".into()
                },
                Command::Heading {
                    row: 9,
                    level: 3,
                    title: "Last".into()
                },
                Command::Include("appendix".into()),
            ]
        );
    }
}
