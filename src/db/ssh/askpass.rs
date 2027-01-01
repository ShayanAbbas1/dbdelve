//! ssh's askpass, for a key with a passphrase and a login with a password.
//! ssh runs DBDelve's own executable with its prompt, and that process hands
//! the prompt to the DBDelve that started ssh, over loopback and by a one-time
//! token, and prints whatever comes back, so neither secret is ever in ssh's
//! environment or arguments for as long as ssh runs. The token is, and works
//! only while the session is opening: a process of the same user that reads
//! ssh's environment in that window can fetch a secret with it. That is the
//! boundary ssh-agent's socket has too.
//!
//! The prompt is judged here, in the process that holds the secrets, so a
//! prompt that names anything but the key or the SSH login is answered by
//! nothing at all.
//!
//! TCP rather than a Unix socket, so the same path serves Windows.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _, Write as _};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Where the askpass process asks, and the token it shows.
const ADDRESS: &str = "DBDELVE_ASKPASS";
const TOKEN: &str = "DBDELVE_ASKPASS_TOKEN";

/// What ssh asks its askpass for a key file's passphrase, and the one prompt
/// the passphrase answers: a server's password or keyboard-interactive prompt,
/// a host key question and a hardware key's PIN never get it. OpenSSH 8.5, the
/// oldest a secret is given to, begins every keyboard-interactive prompt with
/// `(user@host)`, so a server cannot spell this one, nor the SSH login's
/// password prompt from a `ProxyJump` hop.
const KEY_PROMPT: &str = "Enter passphrase for key ";

/// The longest prompt read. ssh's own are far shorter; a longer one is
/// refused rather than read without end.
const PROMPT_LIMIT: usize = 1024;

/// How long one exchange may take, whole, so a stalled or trickling askpass
/// cannot hold up the next.
const ANSWERED_WITHIN: Duration = Duration::from_secs(5);

/// What a session's askpass may hand ssh. Blank is none.
pub(super) struct Secrets {
    pub(super) passphrase: String,
    pub(super) password: String,
    /// `user@host` as ssh's own password prompts name the SSH login: the only
    /// login the password is given to.
    pub(super) login: String,
}

/// Which secrets ssh was handed, each at least once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Answered {
    pub(super) passphrase: bool,
    pub(super) password: bool,
}

/// The secrets, handed to whoever shows the token on a loopback port, each
/// for its own prompt only, for as long as this lives.
pub(super) struct Askpass {
    address: SocketAddr,
    token: String,
    program: OsString,
    answered: Arc<Mutex<Answered>>,
    stop: Arc<AtomicBool>,
}

impl Askpass {
    pub(super) fn serve(secrets: Secrets) -> io::Result<Self> {
        let program = std::env::current_exe()?.into_os_string();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let token = token()?;
        let answered = Arc::<Mutex<Answered>>::default();
        let stop = Arc::<AtomicBool>::default();
        thread::spawn({
            let token = token.clone();
            let answered = answered.clone();
            let stop = stop.clone();
            move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let given = answered
                                .lock()
                                .unwrap_or_else(|poison| poison.into_inner())
                                .password;
                            if let Ok(Some(kind)) = answer(&stream, &token, &secrets, given) {
                                let mut answered =
                                    answered.lock().unwrap_or_else(|poison| poison.into_inner());
                                match kind {
                                    Kind::Passphrase => answered.passphrase = true,
                                    Kind::Password => answered.password = true,
                                }
                            }
                        }
                        Err(_) => thread::sleep(Duration::from_millis(20)),
                    }
                }
            }
        });
        Ok(Self {
            address,
            token,
            program,
            answered,
            stop,
        })
    }

    /// Has ssh run this executable as its askpass, every prompt included, and
    /// told it where to ask.
    pub(super) fn put_on(&self, command: &mut Command) {
        command
            .env("SSH_ASKPASS", &self.program)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env(ADDRESS, self.address.to_string())
            .env(TOKEN, &self.token);
    }

    /// Which secrets ssh was handed.
    pub(super) fn answered(&self) -> Answered {
        *self
            .answered
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

/// Not joined: the thread drops the listener within a poll of seeing `stop`,
/// or once an exchange in flight has run out its time, and nothing waits.
impl Drop for Askpass {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Passphrase,
    Password,
}

/// Which secret `stream` was given, having shown the token, a newline and a
/// prompt that secret answers. Anything else is closed on without a word, and
/// so is a second password prompt once `password_given`: ssh counts password
/// and keyboard-interactive attempts apart, and a host offering both would
/// otherwise get a refused password twice. A passphrase is given as often as
/// asked, since only this machine checks it.
fn answer(
    mut stream: &TcpStream,
    token: &str,
    secrets: &Secrets,
    password_given: bool,
) -> io::Result<Option<Kind>> {
    let deadline = Instant::now() + ANSWERED_WITHIN;
    let left = || {
        Some(deadline.saturating_duration_since(Instant::now()))
            .filter(|left| !left.is_zero())
            .ok_or(io::Error::from(io::ErrorKind::TimedOut))
    };
    stream.set_nonblocking(false)?;
    let longest = token.len() + 1 + PROMPT_LIMIT;
    let mut shown = Vec::new();
    let mut chunk = [0; 256];
    // To the end, or one byte past the longest it may be.
    while shown.len() <= longest {
        stream.set_read_timeout(Some(left()?))?;
        let wanted = (longest + 1 - shown.len()).min(chunk.len());
        match stream.read(&mut chunk[..wanted])? {
            0 => break,
            read => shown.extend_from_slice(&chunk[..read]),
        }
    }
    if shown.len() > longest {
        return Ok(None);
    }
    let (given, rest) = shown.split_at(token.len().min(shown.len()));
    // The newline is what keeps a longer token from passing for this one.
    if !same(given, token.as_bytes()) {
        return Ok(None);
    }
    let Some(prompt) = rest.strip_prefix(b"\n") else {
        return Ok(None);
    };
    let Some((kind, secret)) = reply(&String::from_utf8_lossy(prompt), secrets)
        .filter(|(kind, _)| !(*kind == Kind::Password && password_given))
    else {
        return Ok(None);
    };
    stream.set_write_timeout(Some(left()?))?;
    stream.write_all(secret.as_bytes())?;
    Ok(Some(kind))
}

/// What answers `prompt`, if anything: the passphrase a key file's prompt,
/// the password the SSH login's own password prompt. A host key question, a
/// hardware key's PIN, a `ProxyJump` hop's login and a server's one-time code
/// get nothing.
fn reply<'a>(prompt: &str, secrets: &'a Secrets) -> Option<(Kind, &'a str)> {
    let given = |kind, secret: &'a String| (!secret.is_empty()).then_some((kind, secret.as_str()));
    if prompt.starts_with(KEY_PROMPT) {
        return given(Kind::Passphrase, &secrets.passphrase);
    }
    let login = &secrets.login;
    if login.is_empty() {
        return None;
    }
    // Password authentication's prompt, which ssh writes whole, or a
    // keyboard-interactive one, behind the `(user@host)` ssh puts there.
    let password = prompt == format!("{login}'s password: ")
        || prompt
            .strip_prefix(&format!("({login}) "))
            .is_some_and(asks_for_a_password);
    if !password {
        return None;
    }
    given(Kind::Password, &secrets.password)
}

/// A keyboard-interactive prompt that reads as the login's own password, as
/// PAM's `Password: ` does: `password:` after nothing but words that leave it
/// the login's. A one-time password, a new one or a code is no question the
/// password answers, and every wrong answer counts against the login, so a
/// word not listed is a refusal.
fn asks_for_a_password(prompt: &str) -> bool {
    let prompt = prompt.trim_end().to_ascii_lowercase();
    let Some(before) = prompt.strip_suffix("password:") else {
        return false;
    };
    before.split_whitespace().all(|word| {
        matches!(
            word,
            "enter" | "your" | "the" | "user" | "login" | "account" | "unix" | "ldap" | "domain"
        )
    })
}

/// Every byte compared whatever the first difference, so how long a wrong
/// token took to refuse says nothing about the right one.
fn same(shown: &[u8], token: &[u8]) -> bool {
    shown.len() == token.len()
        && shown
            .iter()
            .zip(token)
            .fold(0, |differs, (shown, token)| differs | (shown ^ token))
            == 0
}

/// 128 bits from the OS, as hex.
fn token() -> io::Result<String> {
    use ring::rand::{SecureRandom as _, SystemRandom};

    let mut bytes = [0; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| io::Error::other("the OS gave no random bytes"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The askpass process's whole run, when ssh started this executable as one:
/// its exit status, having printed a secret or nothing. None when this is not
/// an askpass process.
pub fn askpass(prompt: Option<&OsStr>) -> Option<i32> {
    let address = std::env::var_os(ADDRESS)?;
    let token = std::env::var_os(TOKEN).unwrap_or_default();
    let asked = ask(
        &address.to_string_lossy(),
        &token.to_string_lossy(),
        &prompt.unwrap_or_default().to_string_lossy(),
    );
    let Some(secret) = asked else {
        return Some(1);
    };
    let mut stdout = io::stdout().lock();
    Some(
        match writeln!(stdout, "{secret}").and_then(|()| stdout.flush()) {
            Ok(()) => 0,
            Err(_) => 1,
        },
    )
}

/// What the DBDelve at `address` gives for `token` and `prompt`: the secret
/// that prompt asks for, or nothing.
fn ask(address: &str, token: &str, prompt: &str) -> Option<String> {
    let mut stream = TcpStream::connect_timeout(&address.parse().ok()?, ANSWERED_WITHIN).ok()?;
    stream.set_read_timeout(Some(ANSWERED_WITHIN)).ok()?;
    stream
        .write_all(format!("{token}\n{prompt}").as_bytes())
        .ok()?;
    stream.shutdown(Shutdown::Write).ok()?;
    let mut secret = String::new();
    stream.read_to_string(&mut secret).ok()?;
    (!secret.is_empty()).then_some(secret)
}

/// ssh runs the test binary as its askpass in the live tests, and libtest
/// would read the prompt as a test filter: this answers first, before
/// libtest's own main, as `main` does in the app. The prompt comes from the
/// loader's own arguments, since std may not have read them yet; glibc and
/// dyld pass them to a constructor, musl does not.
#[cfg(all(
    test,
    any(all(target_os = "linux", target_env = "gnu"), target_os = "macos")
))]
#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
static ASKPASS_BEFORE_LIBTEST: unsafe extern "C" fn(
    std::ffi::c_int,
    *const *const std::ffi::c_char,
) = {
    unsafe extern "C" fn before_libtest(
        argc: std::ffi::c_int,
        argv: *const *const std::ffi::c_char,
    ) {
        if std::env::var_os(ADDRESS).is_none() {
            return;
        }
        // SAFETY: the loader passes the process's own argc and argv, each a
        // NUL-terminated string.
        let prompt = (argc > 1 && !argv.is_null()).then(|| unsafe {
            use std::os::unix::ffi::OsStrExt as _;
            OsStr::from_bytes(std::ffi::CStr::from_ptr(*argv.add(1)).to_bytes()).to_owned()
        });
        if let Some(status) = askpass(prompt.as_deref()) {
            std::process::exit(status);
        }
    }
    before_libtest
};

#[cfg(test)]
mod tests {
    use super::*;

    const PROMPT: &str = "Enter passphrase for key '/home/dev/.ssh/id_ed25519': ";

    fn passphrase_only(passphrase: &str) -> Secrets {
        Secrets {
            passphrase: passphrase.to_owned(),
            password: String::new(),
            login: String::new(),
        }
    }

    #[test]
    fn the_right_token_is_given_the_passphrase_and_a_wrong_one_nothing() {
        let askpass = Askpass::serve(passphrase_only("correct horse")).unwrap();
        let address = askpass.address.to_string();

        assert_eq!(ask(&address, &"0".repeat(32), PROMPT), None);
        assert_eq!(ask(&address, &askpass.token[..31], PROMPT), None);
        assert_eq!(ask(&address, &format!("{}0", askpass.token), PROMPT), None);
        assert_eq!(askpass.answered(), Answered::default());

        assert_eq!(
            ask(&address, &askpass.token, PROMPT).as_deref(),
            Some("correct horse")
        );
        assert!(askpass.answered().passphrase);
        // ssh asks again after a passphrase that did not decrypt the key.
        assert_eq!(
            ask(&address, &askpass.token, PROMPT).as_deref(),
            Some("correct horse")
        );

        let token = askpass.token.clone();
        drop(askpass);
        let deadline = Instant::now() + Duration::from_secs(5);
        while ask(&address, &token, PROMPT).is_some() {
            assert!(Instant::now() < deadline, "still answering once dropped");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_trickling_askpass_is_cut_off_whole_not_per_byte() {
        let askpass = Askpass::serve(passphrase_only("correct horse")).unwrap();
        let mut trickle = TcpStream::connect(askpass.address).unwrap();
        let started = Instant::now();
        let answered = thread::spawn(move || {
            let mut answer = Vec::new();
            for byte in askpass.token.bytes() {
                if trickle.write_all(&[byte]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(500));
            }
            let _ = trickle.read_to_end(&mut answer);
            answer
        });
        let answer = answered.join().unwrap();
        assert!(answer.is_empty(), "a trickled token was answered");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn only_a_key_files_prompt_is_answered() {
        let askpass = Askpass::serve(passphrase_only("correct horse")).unwrap();
        let address = askpass.address.to_string();
        for prompt in [
            "dev@bastion's password: ",
            "(dev@bastion) Enter passphrase for key '/k': ",
            "(dev@bastion) Password: ",
            "Are you sure you want to continue connecting (yes/no/[fingerprint])? ",
            "Enter PIN for ED25519-SK key /home/dev/.ssh/id_ed25519_sk: ",
            "Confirm user presence for key ED25519-SK SHA256:x",
            "",
        ] {
            assert_eq!(ask(&address, &askpass.token, prompt), None, "{prompt}");
        }
        assert_eq!(askpass.answered(), Answered::default());
    }

    fn both_secrets() -> Secrets {
        Secrets {
            passphrase: "correct horse".to_owned(),
            password: "hunter2".to_owned(),
            login: "dev@bastion".to_owned(),
        }
    }

    #[test]
    fn the_password_answers_only_the_ssh_logins_own_password_prompts() {
        let secrets = both_secrets();
        assert_eq!(
            reply(PROMPT, &secrets),
            Some((Kind::Passphrase, "correct horse"))
        );
        for prompt in [
            "dev@bastion's password: ",
            "(dev@bastion) Password: ",
            "(dev@bastion) password:",
            "(dev@bastion) LDAP password: ",
            "(dev@bastion) Enter your password: ",
        ] {
            assert_eq!(
                reply(prompt, &secrets),
                Some((Kind::Password, "hunter2")),
                "{prompt}"
            );
        }
        for prompt in [
            // A `ProxyJump` hop's own login.
            "ops@jump's password: ",
            "(ops@jump) Password: ",
            // The hop's server spelling the SSH login's prompts, behind the
            // prefix ssh puts on whatever a server asks.
            "(ops@jump) dev@bastion's password: ",
            "(ops@jump) (dev@bastion) Password: ",
            "(dev@bastion) Verification code: ",
            "(dev@bastion) One-time password: ",
            "(dev@bastion) OTP password: ",
            "(dev@bastion) New password: ",
            "(dev@bastion) Retype new password: ",
            "root@bastion's password: ",
            "dev@bastion.example.com's password: ",
            "Are you sure you want to continue connecting (yes/no/[fingerprint])? ",
            "",
        ] {
            assert_eq!(reply(prompt, &secrets), None, "{prompt}");
        }
    }

    #[test]
    fn the_password_is_given_once_and_the_passphrase_as_often_as_asked() {
        let askpass = Askpass::serve(both_secrets()).unwrap();
        let address = askpass.address.to_string();
        let asked = |prompt: &str| ask(&address, &askpass.token, prompt);

        let long = format!("(dev@bastion) {}Password: ", " ".repeat(PROMPT_LIMIT));
        assert_eq!(asked(&long), None, "a prompt past the limit");
        assert_eq!(asked(PROMPT).as_deref(), Some("correct horse"));
        assert_eq!(
            asked("dev@bastion's password: ").as_deref(),
            Some("hunter2")
        );
        // The same host asking again by keyboard-interactive gets nothing.
        assert_eq!(asked("(dev@bastion) Password: "), None);
        assert_eq!(asked(PROMPT).as_deref(), Some("correct horse"));
        assert_eq!(
            askpass.answered(),
            Answered {
                passphrase: true,
                password: true
            }
        );
    }

    #[test]
    fn a_token_is_128_random_bits() {
        let token = token().unwrap();
        assert_eq!(token.len(), 32);
        assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(token, super::token().unwrap());
    }
}
