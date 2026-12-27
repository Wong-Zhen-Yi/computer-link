//! Getting PowerShell through SSH to a Windows computer unharmed: the script on
//! the way there, and its error stream on the way back.

use super::ssh::{base64_encode, encode_powershell_utf16le_base64};

/// `cmd.exe`, which OpenSSH starts on Windows, takes 8191 characters. The rest
/// is room for the `cmd.exe /c "…"` around the command.
const LONGEST_COMMAND: usize = 8000;

/// What to run over SSH, and what to send to its standard input.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Invocation {
    pub(super) command: String,
    pub(super) stdin: Option<Vec<u8>>,
}

impl From<String> for Invocation {
    fn from(command: String) -> Self {
        Self {
            command,
            stdin: None,
        }
    }
}

/// Runs `script` with `exe`. A script too long for a command line goes through
/// standard input instead.
pub(super) fn invocation(exe: &str, script: &str) -> Invocation {
    let encoded = encode_powershell_utf16le_base64(script);
    let command = format!("{exe} -NoProfile -NonInteractive -EncodedCommand {encoded}");
    if command.len() <= LONGEST_COMMAND {
        return command.into();
    }
    // Ends with 1 after a failed last command, as `-EncodedCommand` does.
    let script = format!("{script}\nif (-not $?) {{ exit 1 }}");
    let reader = encode_powershell_utf16le_base64(
        "$s = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String([Console]::In.ReadToEnd())); \
         . ([ScriptBlock]::Create($s))",
    );
    Invocation {
        command: format!("{exe} -NoProfile -NonInteractive -EncodedCommand {reader}"),
        stdin: Some(base64_encode(script.as_bytes()).into_bytes()),
    }
}

/// The script inside `powershell -Command "…"`, when the whole command is one.
///
/// `cmd.exe` doesn't know `\"`, so it reads a `|` after one as its own pipe and
/// the script falls apart. Sent as `-EncodedCommand` it arrives whole. `None`
/// for anything `cmd.exe` might have to act on itself.
pub(super) fn nested_script(command: &str) -> Option<String> {
    let mut rest = command.trim();
    let (exe, after) = rest.split_once(char::is_whitespace)?;
    if !["powershell", "powershell.exe"]
        .iter()
        .any(|name| exe.eq_ignore_ascii_case(name))
    {
        return None;
    }
    rest = after.trim_start();
    loop {
        let (flag, after) = rest.split_once(char::is_whitespace)?;
        rest = after.trim_start();
        match flag.to_ascii_lowercase().as_str() {
            "-noprofile" | "-nop" | "-nologo" | "-noninteractive" => {}
            "-executionpolicy" | "-ep" | "-ex" => {
                rest = rest.split_once(char::is_whitespace)?.1.trim_start();
            }
            "-command" | "-c" => break,
            _ => return None,
        }
    }
    if has_cmd_variable(rest) {
        return None;
    }
    match rest.strip_prefix('"') {
        Some(quoted) => {
            let inner = quoted.strip_suffix('"')?;
            // A bare quote inside ends the argument: more follows it. An even
            // number of backslashes before `"` leaves the quote unescaped.
            let bare = inner.char_indices().any(|(i, c)| {
                c == '"' && inner[..i].bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 0
            });
            if bare || inner.ends_with('\\') {
                return None;
            }
            Some(inner.replace("\\\"", "\""))
        }
        // The caller's own shell already took the quotes off.
        None => {
            let lower = rest.to_ascii_lowercase();
            let cmds = rest.contains(['&', '^'])
                || lower.contains(">nul")
                || lower.contains("> nul")
                || lower
                    .split('|')
                    .any(|stage| stage.trim_start().starts_with("find "));
            if cmds {
                return None;
            }
            Some(rest.to_owned())
        }
    }
}

/// Whether `text` has a `%NAME%` for `cmd.exe` to fill in.
fn has_cmd_variable(text: &str) -> bool {
    let parts: Vec<&str> = text.split('%').collect();
    if parts.len() < 3 {
        return false;
    }
    // Only segments with `%` on both sides can be `%NAME%`.
    parts[1..parts.len() - 1].iter().any(|name| {
        name.len() > 1
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && name.chars().any(|c| !c.is_ascii_digit())
    })
}

/// Turns the CLIXML that PowerShell writes to a redirected error stream back
/// into its messages, without the progress records.
pub(super) fn plain_errors(text: &str) -> String {
    if !text.contains("#< CLIXML") {
        return text.to_owned();
    }
    let mut out = String::new();
    let text = text.replace("#< CLIXML\r\n", "").replace("#< CLIXML\n", "");
    let mut rest = text.as_str();
    while let Some(start) = rest.find("<Objs ") {
        out.push_str(&rest[..start]);
        let (xml, after) = match rest[start..].find("</Objs>") {
            Some(end) => rest[start..].split_at(end + "</Objs>".len()),
            None => (&rest[start..], ""),
        };
        for message in xml.split("<S S=\"").skip(1) {
            if let Some((_, body)) = message.split_once("\">") {
                // Literal `<` inside CLIXML text is always `&lt;`, so stopping
                // at `<` drops both `</S>` and any raw XML after a truncation.
                out.push_str(&unescape(body.split('<').next().unwrap_or(body)));
            }
        }
        rest = after;
    }
    out.push_str(rest);
    out.replace("#< CLIXML", "")
}

fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("_x") {
        out.push_str(&rest[..at]);
        let code = rest
            .get(at + 2..at + 6)
            .filter(|_| rest.as_bytes().get(at + 6) == Some(&b'_'))
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .and_then(char::from_u32);
        match code {
            Some('\r') => rest = &rest[at + 7..],
            Some(c) => {
                out.push(c);
                rest = &rest[at + 7..];
            }
            None => {
                out.push_str("_x");
                rest = &rest[at + 2..];
            }
        }
    }
    out.push_str(rest);
    out.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_scripts_go_through_standard_input() {
        let short = invocation("powershell.exe", "Get-Date");
        assert!(short.stdin.is_none());
        let long = invocation("powershell.exe", &"Get-Date; ".repeat(700));
        assert!(long.command.len() <= LONGEST_COMMAND);
        assert!(long.stdin.is_some());
    }

    #[test]
    fn whole_nested_powershell_commands_are_taken_apart() {
        for (command, script) in [
            (
                r#"powershell -NoProfile -Command "gci | ? { $_.Name -in @(\"a\",\"b\") }""#,
                r#"gci | ? { $_.Name -in @("a","b") }"#,
            ),
            (
                "powershell.exe -ExecutionPolicy Bypass -c Get-Process | Where-Object { $_.Id -gt 4 }",
                "Get-Process | Where-Object { $_.Id -gt 4 }",
            ),
            (
                r#"PowerShell -Command "gci | % { $_.Name }""#,
                "gci | % { $_.Name }",
            ),
            (
                r#"powershell -Command "gci | % { $_.Name }; $x = 10%20""#,
                "gci | % { $_.Name }; $x = 10%20",
            ),
            (
                r#"powershell -Command Get-ChildItem "C:\""#,
                r#"Get-ChildItem "C:\""#,
            ),
        ] {
            assert_eq!(nested_script(command).as_deref(), Some(script), "{command}");
        }
    }

    #[test]
    fn commands_that_cmd_must_read_stay_as_they_are() {
        for command in [
            "dir",
            "powershell -File x.ps1",
            "powershell -EncodedCommand AAAA",
            r#"powershell -Command "gc %APPDATA%\x.log""#,
            r#"powershell -Command "Get-Date" & echo done"#,
            r#"powershell -Command "echo C:\\" & echo done ""#,
            r#"powershell -Command "Get-Date" | findstr "2026""#,
            "powershell -Command Get-Date > nul",
            r#"powershell -Command Get-Service | find "Run""#,
        ] {
            assert_eq!(nested_script(command), None, "{command}");
        }
    }

    #[test]
    fn errors_are_text_and_progress_is_dropped() {
        let raw = "#< CLIXML\r\nnative line\r\n<Objs Version=\"1.1.0.1\" xmlns=\"x\"><Obj S=\"progress\" RefId=\"0\"><MS><S N=\"Activity\">Preparing</S></MS></Obj><S S=\"Error\">bad &lt;path&gt;_x000D__x000A_</S><S S=\"Error\">At line:1 my_xfile_x000D__x000A_</S></Objs>";
        assert_eq!(
            plain_errors(raw),
            "native line\r\nbad <path>\nAt line:1 my_xfile\n"
        );
        let truncated = "#< CLIXML\r\n<Objs Version=\"1.1.0.1\"><S S=\"Error\">first part\n[… 100 bytes left out …]\n<Obj S=\"progress\"><MS><S N=\"Activity\">Preparing</S></MS></Obj><S S=\"Error\">tail_x000A_</S></Objs>";
        assert_eq!(
            plain_errors(truncated),
            "first part\n[… 100 bytes left out …]\ntail\n"
        );
        let quiet =
            "#< CLIXML\r\n<Objs Version=\"1.1.0.1\" xmlns=\"x\"><Obj S=\"progress\"></Obj></Objs>";
        assert_eq!(plain_errors(quiet), "");
        assert_eq!(plain_errors("plain <Objs "), "plain <Objs ");
    }
}
