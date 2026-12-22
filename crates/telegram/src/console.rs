use std::io::{self, IsTerminal, Write};

/// Read one login answer without blocking the async runtime. Codes and passwords
/// can be hidden when reading from a terminal. A shutdown can interrupt the caller
/// even when an interactive terminal is still waiting for a line.
pub async fn prompt_login_input(prompt: &str, hidden: bool) -> io::Result<String> {
    let prompt = prompt.to_owned();
    let (send, recv) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("telegram-login-input".into())
        .spawn(move || {
            let result = if hidden && io::stdin().is_terminal() {
                rpassword::prompt_password(prompt)
            } else {
                let read = || {
                    eprint!("{prompt}");
                    io::stderr().flush()?;
                    let mut input = String::new();
                    if io::stdin().read_line(&mut input)? == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "Telegram login input was closed",
                        ));
                    }
                    Ok(input.trim_end_matches(['\r', '\n']).to_owned())
                };
                read()
            };
            let _ = send.send(result);
        })?;
    recv.await
        .map_err(|_| io::Error::other("Telegram login input was interrupted"))?
}
