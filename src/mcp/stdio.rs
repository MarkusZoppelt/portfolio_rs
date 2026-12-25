//! Reads and writes the messages of the MCP server.
//!
//! The `rmcp` library ignores input that is not valid JSON. Clients expect an
//! error response instead. This module checks each line first, answers invalid
//! ones itself and passes the rest on. All output goes through a single task,
//! so that two messages never mix.

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

/// The size of the buffers between this module and `rmcp`, in bytes.
const PIPE: usize = 1 << 16;

/// Returns the error response for a line that is not valid JSON.
pub fn parse_error_line(err: &serde_json::Error) -> Vec<u8> {
    let msg = serde_json::json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": { "code": -32700, "message": format!("Parse error: {err}") }
    });
    let mut out = serde_json::to_vec(&msg).expect("static JSON serializes");
    out.push(b'\n');
    out
}

/// The parameter that a request must have, by method.
///
/// Without it, `rmcp` would answer that the method does not exist. The correct
/// error is that the parameters are not valid.
const REQUIRED_PARAM: &[(&str, &str)] = &[("tools/call", "name"), ("resources/read", "uri")];

fn error_line(id: serde_json::Value, code: i64, message: String) -> Vec<u8> {
    let msg = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    });
    let mut out = serde_json::to_vec(&msg).expect("JSON serializes");
    out.push(b'\n');
    out
}

/// Returns an error response for a request that `rmcp` would not answer
/// correctly.
///
/// - A list of requests, or a message that is not an object, gets the code
///   -32600. MCP does not support lists.
/// - A request without its required parameter gets the code -32602.
///
/// Returns `None` for all other requests.
fn invalid_request_reply(line: &str) -> Option<Vec<u8>> {
    let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    if v.is_array() {
        return Some(error_line(
            serde_json::Value::Null,
            -32600,
            "Invalid Request: batch requests are not supported".to_string(),
        ));
    }
    if !v.is_object() {
        return Some(error_line(
            serde_json::Value::Null,
            -32600,
            "Invalid Request: expected a JSON-RPC object".to_string(),
        ));
    }
    let id = v.get("id")?.clone();
    let method = v.get("method")?.as_str()?;
    if method == "tools/call" {
        if let Some(args) = v.get("params").and_then(|p| p.get("arguments")) {
            if !args.is_object() && !args.is_null() {
                return Some(error_line(
                    id,
                    -32602,
                    "Invalid params: tools/call \"arguments\" must be an object".to_string(),
                ));
            }
        }
    }
    let (_, param) = REQUIRED_PARAM.iter().find(|(m, _)| *m == method)?;
    if v.get("params")
        .and_then(|p| p.get(*param))
        .is_some_and(|x| x.is_string())
    {
        return None;
    }
    Some(error_line(
        id,
        -32602,
        format!("Invalid params: {method} requires a string \"{param}\""),
    ))
}

/// Returns `true` if a line is valid JSON and `false` if it is empty.
fn check_line(line: &str) -> Result<bool, serde_json::Error> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    serde_json::from_str::<serde::de::IgnoredAny>(trimmed).map(|_| true)
}

/// Checks all messages from `input` before `rmcp` receives them.
///
/// Returns a reader and a writer for `rmcp`, and the task that writes to
/// `output`. The task ends when both sides are closed.
pub fn filtered<R, W>(
    input: R,
    output: W,
) -> (
    tokio::io::DuplexStream,
    tokio::io::DuplexStream,
    tokio::task::JoinHandle<()>,
)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (rmcp_in, mut feed) = tokio::io::duplex(PIPE);
    let (rmcp_out, drain) = tokio::io::duplex(PIPE);
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();

    // Single stdout writer.
    let writer = tokio::spawn(async move {
        let mut output = output;
        while let Some(chunk) = rx.recv().await {
            if output.write_all(&chunk).await.is_err() || output.flush().await.is_err() {
                break;
            }
        }
    });

    // rmcp output -> writer (line by line, so a parse error never splits a reply).
    let tx_out = tx.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(drain);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match lines.read_until(b'\n', &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx_out.send(buf.clone()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    // stdin -> rmcp, answering unparsable lines here.
    tokio::spawn(async move {
        let mut lines = BufReader::new(input);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match lines.read_until(b'\n', &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let text = String::from_utf8_lossy(&buf);
            match check_line(&text) {
                Ok(false) => {}
                Ok(true) => {
                    if let Some(reply) = invalid_request_reply(&text) {
                        if tx.send(reply).is_err() {
                            break;
                        }
                        continue;
                    }
                    if !buf.ends_with(b"\n") {
                        buf.push(b'\n');
                    }
                    if feed.write_all(&buf).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    eprintln!("portfolio_rs MCP server: ignoring malformed input line ({e})");
                    if tx.send(parse_error_line(&e)).is_err() {
                        break;
                    }
                }
            }
        }
        // EOF on stdin: dropping `feed` closes rmcp's input so it shuts down.
        let _ = feed.shutdown().await;
    });

    (rmcp_in, rmcp_out, writer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_lines() {
        assert!(!check_line("   \n").unwrap());
        assert!(check_line("{\"jsonrpc\":\"2.0\"}\n").unwrap());
        assert!(check_line("this is not json\n").is_err());
        assert!(check_line("{\"a\":").is_err());
        let e = check_line("nope").unwrap_err();
        let v: serde_json::Value = serde_json::from_slice(&parse_error_line(&e)).unwrap();
        assert_eq!(v["error"]["code"], -32700);
        assert!(v["id"].is_null());
    }

    #[test]
    fn missing_tool_name_is_invalid_params() {
        let r =
            invalid_request_reply(r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{}}"#)
                .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&r).unwrap();
        assert_eq!(v["error"]["code"], -32602);
        assert_eq!(v["id"], 7);
        assert!(invalid_request_reply(
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"x"}}"#
        )
        .is_none());
        assert!(invalid_request_reply(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#).is_none());
    }

    /// Batches and non-object messages are -32600 with id null.
    /// Non-object tool arguments are -32602.
    #[test]
    fn batch_and_bad_arguments_are_rejected() {
        let parse = |r: Vec<u8>| serde_json::from_slice::<serde_json::Value>(&r).unwrap();
        for line in [
            "[1,2]",
            "[]",
            r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#,
            "42",
        ] {
            let v = parse(invalid_request_reply(line).unwrap());
            assert_eq!(v["error"]["code"], -32600, "{line}");
            assert!(v["id"].is_null(), "{line}");
        }
        for args in ["[1]", "\"x\"", "3"] {
            let line = format!(
                r#"{{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{{"name":"get_positions","arguments":{args}}}}}"#
            );
            let v = parse(invalid_request_reply(&line).unwrap());
            assert_eq!(v["error"]["code"], -32602, "{line}");
            assert_eq!(v["id"], 9);
        }
        assert!(invalid_request_reply(
            r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"x","arguments":{}}}"#
        )
        .is_none());
    }

    use std::time::Duration;
    use tokio::io::{AsyncReadExt, DuplexStream};

    /// A stdout that rejects every write: its reading end is gone.
    fn broken_stdout() -> DuplexStream {
        let (out, gone) = tokio::io::duplex(PIPE);
        drop(gone);
        out
    }

    const LIMIT: Duration = Duration::from_secs(10);

    /// Write to `stream` until the peer is gone (the task holding it exited).
    async fn until_closed(stream: &mut DuplexStream, line: &[u8]) {
        tokio::time::timeout(LIMIT, async {
            while stream.write_all(line).await.is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer task exits");
    }

    async fn read_line(r: &mut BufReader<DuplexStream>) -> serde_json::Value {
        let mut line = String::new();
        tokio::time::timeout(LIMIT, r.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    /// Valid lines reach rmcp (blank lines are dropped, a final line without
    /// a newline gets one), bad lines are answered on stdout, and rmcp's
    /// replies are relayed to stdout.
    #[tokio::test]
    async fn filters_forwards_and_relays() {
        let (mut stdin, input) = tokio::io::duplex(PIPE);
        let (output, stdout) = tokio::io::duplex(PIPE);
        let (mut rmcp_in, mut rmcp_out, writer) = filtered(input, output);
        let mut stdout = BufReader::new(stdout);

        stdin
            .write_all(b"\n   \nnot json\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        assert_eq!(read_line(&mut stdout).await["error"]["code"], -32700);
        stdin.write_all(b"[1]\n").await.unwrap();
        assert_eq!(read_line(&mut stdout).await["error"]["code"], -32600);
        stdin
            .write_all(b"{\"id\":2,\"method\":\"x\"}")
            .await
            .unwrap();
        stdin.shutdown().await.unwrap();
        drop(stdin);

        let mut forwarded = String::new();
        tokio::time::timeout(LIMIT, rmcp_in.read_to_string(&mut forwarded))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            forwarded,
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n{\"id\":2,\"method\":\"x\"}\n"
        );

        rmcp_out
            .write_all(b"{\"id\":1,\"result\":{}}\n")
            .await
            .unwrap();
        assert_eq!(read_line(&mut stdout).await["id"], 1);
        drop(rmcp_out);
        tokio::time::timeout(LIMIT, writer).await.unwrap().unwrap();
    }

    /// Once stdout fails, the writer stops, and every task that then has a
    /// reply to send gives up instead of spinning.
    #[tokio::test]
    async fn stops_when_stdout_fails() {
        for second in [&b"still not json\n"[..], b"[1]\n"] {
            let (mut stdin, input) = tokio::io::duplex(PIPE);
            let (_rmcp_in, mut rmcp_out, writer) = filtered(input, broken_stdout());
            stdin.write_all(b"not json\n").await.unwrap();
            tokio::time::timeout(LIMIT, writer).await.unwrap().unwrap();

            // The stdin task's next reply has no writer: it exits and drops stdin.
            stdin.write_all(second).await.unwrap();
            until_closed(&mut stdin, b"\n").await;
            // So does the relay of rmcp output.
            until_closed(&mut rmcp_out, b"{}\n").await;
        }
    }

    /// When rmcp's input is gone, the stdin task stops forwarding and exits
    /// although stdin is still open.
    #[tokio::test]
    async fn stops_when_rmcp_input_closes() {
        let (mut stdin, input) = tokio::io::duplex(PIPE);
        let (output, _stdout) = tokio::io::duplex(PIPE);
        let (rmcp_in, rmcp_out, writer) = filtered(input, output);
        drop(rmcp_in);
        drop(rmcp_out);
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        // The writer ends only when both sender tasks have exited.
        tokio::time::timeout(LIMIT, writer).await.unwrap().unwrap();
        until_closed(&mut stdin, b"\n").await;
    }
}
