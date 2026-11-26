#![windows_subsystem = "windows"]

use std::{
    env, fs, io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream}, os::windows::process::CommandExt,
    path::{Path, PathBuf}, process::{Command, Stdio},
    sync::{Arc, Mutex, mpsc}, thread, time::{Duration, Instant},
};

const HOST: &str = match option_env!("PUENTE_BIND") {
    Some(host) => host,
    None => "127.0.0.1:47839",
};
const PAGE: &str = include_str!("index.html");
const MAX_BODY: usize = 8 * 1024 * 1024;
const HIDDEN: u32 = 0x0800_0000;
type Answer = Result<String, String>;

fn local_url() -> String {
    format!("http://{HOST}")
}

#[link(name = "bcrypt")]
unsafe extern "system" {
    fn BCryptGenRandom(algorithm: isize, buffer: *mut u8, length: u32, flags: u32) -> i32;
}
#[link(name = "user32")]
unsafe extern "system" {
    fn MessageBoxW(window: isize, text: *const u16, title: *const u16, flags: u32) -> i32;
}

fn nonce() -> io::Result<String> {
    let mut data = [0_u8; 24];
    let result = unsafe { BCryptGenRandom(0, data.as_mut_ptr(), data.len() as u32, 2) };
    if result != 0 { return Err(io::Error::other("No se pudo iniciar la sesión local.")); }
    Ok(data.iter().map(|b| format!("{b:02x}")).collect())
}

struct App {
    token: String,
    directory: PathBuf,
    board: Mutex<()>,
    turn: Mutex<()>,
}

fn command(path: impl AsRef<Path>) -> Command {
    let mut cmd = Command::new(path.as_ref());
    cmd.creation_flags(HIDDEN);
    for key in ["CODEX_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY"] {
        cmd.env_remove(key);
    }
    cmd
}

fn codex() -> Command {
    let configured = option_env!("PUENTE_CODEX_PATH").map(Path::new).filter(|path| path.is_file());
    command(configured.unwrap_or(Path::new("codex.exe")))
}

fn agy() -> Command {
    let path = env::var_os("LOCALAPPDATA").map(PathBuf::from)
        .map(|root| root.join("agy/bin/agy.exe")).filter(|path| path.is_file());
    command(path.as_deref().unwrap_or(Path::new("agy.exe")))
}

fn drain(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut output = Vec::new();
        let _ = pipe.read_to_end(&mut output);
        String::from_utf8_lossy(&output).into_owned()
    })
}

fn run(mut cmd: Command, input: String, seconds: u64) -> Answer {
    run_process(&mut cmd, input, seconds, false)
}

fn run_process(cmd: &mut Command, input: String, seconds: u64, transcript: bool) -> Answer {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|e| format!("No se pudo abrir el cliente: {e}"))?;
    let out = drain(child.stdout.take().unwrap());
    let err = drain(child.stderr.take().unwrap());
    let mut stdin = child.stdin.take().unwrap();
    thread::spawn(move || { let _ = stdin.write_all(input.as_bytes()); });
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? { break status; }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("El cliente superó el tiempo de espera.".into());
        }
        thread::sleep(Duration::from_millis(60));
    };
    let output = out.join().unwrap_or_default();
    let error = err.join().unwrap_or_default();
    if transcript {
        Ok(format!("Código de salida: {}\n\n{output}{error}", status.code().unwrap_or(-1)))
    } else if status.success() { Ok(output) }
    else {
        Err(error.lines().rev().find(|line| {
            let lower = line.to_ascii_lowercase();
            lower.contains("error") || lower.contains("quota") || lower.contains("limit")
        }).or_else(|| error.lines().last()).or_else(|| output.lines().next())
            .unwrap_or("El cliente devolvió un error.").chars().take(500).collect())
    }
}

fn rpc_id(line: &str, id: u8) -> bool {
    let key = format!("\"id\":{id}");
    line.split_once(&key).is_some_and(|(_, rest)| rest.starts_with(',') || rest.starts_with('}'))
}

fn codex_info(cwd: &Path) -> Answer {
    let mut child = codex().args(["app-server", "--stdio"]).current_dir(cwd)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
        .spawn().map_err(|e| e.to_string())?;
    let mut input = child.stdin.take().unwrap();
    let (send, receive) = mpsc::channel();
    let stdout = child.stdout.take().unwrap();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if send.send(line).is_err() { break; }
        }
    });
    let result = (|| {
        let query = |id| -> Answer {
            let deadline = Instant::now() + Duration::from_secs(12);
            loop {
                let line = receive.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .map_err(|_| "Codex no respondió a la consulta de cuenta.".to_owned())?;
                if rpc_id(&line, id) { return Ok(line); }
            }
        };
        writeln!(input, "{}", r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"puente","version":"1.0.0"}}}"#).map_err(|e| e.to_string())?;
        query(1)?;
        writeln!(input, "{}", r#"{"method":"initialized"}"#).map_err(|e| e.to_string())?;
        writeln!(input, "{}", r#"{"id":2,"method":"model/list","params":{"limit":100,"includeHidden":false}}"#).map_err(|e| e.to_string())?;
        let models = query(2)?;
        writeln!(input, "{}", r#"{"id":3,"method":"account/rateLimits/read"}"#).map_err(|e| e.to_string())?;
        let limits = query(3)?;
        Ok(format!("[{models},{limits}]"))
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn workspace(app: &App) -> io::Result<PathBuf> {
    let path = app.directory.join("sesion");
    fs::create_dir_all(&path)?;
    Ok(path)
}

fn project_dir(raw: &str) -> Result<PathBuf, String> {
    let path = Path::new(raw.trim());
    if !path.is_absolute() {
        return Err("Introduce la ruta completa de la carpeta del proyecto.".into());
    }
    let dir = path.canonicalize().map_err(|e| format!("No se pudo abrir la carpeta: {e}"))?;
    if !dir.is_dir() || dir.parent().is_none() {
        return Err("Elige una carpeta de proyecto, como C:\\Proyectos\\MiApp.".into());
    }
    // Normal drive paths keep both Windows clients' workspace detection consistent.
    let path = dir.to_string_lossy();
    if let Some(drive) = path.strip_prefix(r"\\?\") {
        if drive.as_bytes().get(1) == Some(&b':') {
            return Ok(PathBuf::from(drive));
        }
    }
    Ok(dir)
}

fn project_entry(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let relative = Path::new(relative.trim_end_matches('\r'));
    if relative.components().any(|part| !matches!(part, std::path::Component::Normal(_))) {
        return Err("La ruta debe estar dentro del proyecto.".into());
    }
    let canonical_root = root.canonicalize().map_err(|e| e.to_string())?;
    let entry = root.join(relative).canonicalize().map_err(|e| e.to_string())?;
    if !entry.starts_with(canonical_root) {
        return Err("La ruta apunta fuera del proyecto.".into());
    }
    Ok(entry)
}

fn project_files(app: &App, route: &str, body: &str) -> Answer {
    let (root, rest) = body.split_once('\n').ok_or("Falta la ruta del proyecto.")?;
    let root = project_dir(root)?;
    if route == "/project-test" {
        let _guard = app.turn.try_lock().map_err(|_| "Espera el turno actual o pausa la tarea para probar el proyecto.")?;
        let mut cmd = match rest {
            "rust" if root.join("Cargo.toml").is_file() => {
                let mut cmd = command("cargo.exe");
                cmd.arg("test");
                cmd
            }
            "node" if root.join("package.json").is_file() => {
                let mut cmd = command("cmd.exe");
                cmd.args(["/d", "/c", "npm test"]);
                cmd
            }
            "python" => {
                let mut cmd = command("python.exe");
                cmd.args(["-m", "pytest"]);
                cmd
            }
            _ => return Err("No se encontró el proyecto o el comando de prueba seleccionado.".into()),
        };
        cmd.current_dir(root);
        return run_process(&mut cmd, String::new(), 300, true);
    }
    let (relative, remainder) = rest.split_once('\n').unwrap_or((rest, ""));
    let entry = project_entry(&root, relative)?;
    match route {
        "/project-tree" => {
            let mut entries = fs::read_dir(entry).map_err(|e| e.to_string())?.filter_map(Result::ok)
                .filter_map(|entry| {
                    let name = entry.file_name().into_string().ok()?;
                    let kind = entry.file_type().ok()?;
                    if kind.is_symlink() || name == ".git" || !(kind.is_dir() || kind.is_file()) {
                        return None;
                    }
                    Some((!kind.is_dir(), name))
                }).collect::<Vec<_>>();
            entries.sort_unstable();
            Ok(entries.into_iter().take(600).map(|(file, name)| {
                format!("{}\t{name}\n", if file { "archivo" } else { "carpeta" })
            }).collect())
        }
        "/project-file" | "/project-save" => {
            if !entry.is_file() || fs::metadata(&entry).map_err(|e| e.to_string())?.len() > 512 * 1024 {
                return Err("El visor abre archivos de texto UTF-8 de hasta 512 KB.".into());
            }
            if route == "/project-file" {
                return fs::read_to_string(entry).map_err(|_| "El archivo no se pudo abrir como texto UTF-8.".into());
            }
            let _guard = app.turn.try_lock().map_err(|_| "Pausa la tarea antes de guardar cambios manuales.")?;
            let (length, contents) = remainder.split_once('\n').ok_or("Falta el contenido del archivo.")?;
            let length = length.parse::<usize>().map_err(|_| "Versión de archivo inválida.")?;
            let (original, edited) = contents.split_at_checked(length).ok_or("Contenido del archivo inválido.")?;
            if edited.len() > 512 * 1024 {
                return Err("El texto supera el tamaño del editor.".into());
            }
            if fs::read_to_string(&entry).map_err(|e| e.to_string())? != original {
                return Err("El archivo cambió en disco. Vuelve a abrirlo antes de guardar.".into());
            }
            let temporary = entry.with_file_name(format!(".puente-{}.tmp", nonce().map_err(|e| e.to_string())?));
            fs::write(&temporary, edited).and_then(|_| fs::rename(&temporary, &entry)).map_err(|e| {
                let _ = fs::remove_file(temporary);
                e.to_string()
            })?;
            Ok("Archivo guardado.".into())
        }
        _ => Err("Operación de proyecto desconocida.".into()),
    }
}

fn execute(app: &App, route: &str, model: &str, project_mode: &str, body: String) -> Answer {
    let dir = workspace(app).map_err(|e| e.to_string())?;
    match route {
        "/project-tree" | "/project-file" | "/project-save" | "/project-test" => project_files(app, route, &body),
        "/codex-info" => codex_info(&dir),
        "/agy-models" => {
            let mut cmd = agy();
            cmd.current_dir(dir).arg("models");
            run(cmd, String::new(), 20)
        }
        "/agy-usage" => {
            let mut cmd = agy();
            cmd.current_dir(dir).args(["-p", "/usage", "--output-format", "json", "--print-timeout", "18s"]);
            run(cmd, String::new(), 20)
        }
        "/codex-turn" | "/agy-turn" => {
            if model.is_empty() || model.len() > 90 || !model.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b)) {
                return Err("El identificador del modelo no es válido.".into());
            }
            let _guard = app.turn.try_lock().map_err(|_| "Hay otro turno en curso.")?;
            let (dir, edit, body) = match project_mode {
                "" => (dir, false, body),
                "codex" | "both" => {
                    let (path, prompt) = body.split_once('\n').ok_or("Falta la carpeta del proyecto.")?;
                    (project_dir(path)?, route == "/codex-turn" || project_mode == "both", prompt.into())
                }
                _ => return Err("Modo de permisos desconocido.".into()),
            };
            let mut cmd = if route == "/codex-turn" { codex() } else { agy() };
            cmd.current_dir(dir);
            if route == "/codex-turn" {
                let sandbox = if edit { "workspace-write" } else { "read-only" };
                cmd.args(["-a", "never", "exec", "--ignore-user-config", "-c", "features.prefer_mxc=true",
                    "--sandbox", sandbox, "--ephemeral",
                    "--skip-git-repo-check", "--model", model, "-"]);
            } else {
                cmd.args(["--sandbox", "--mode", if edit { "accept-edits" } else { "plan" },
                    "--settings", r#"{"allowNonWorkspaceAccess":false,"toolPermission":"request-review","permissions":{"deny":["command(*)"]}}"#,
                    "--model", model, "--input-format", "stream-json",
                    "--output-format", "stream-json", "--print-timeout", "285s"]);
            }
            run(cmd, body, 300)
        }
        "/cerebro" => {
            let project = body.trim();
            if project.is_empty() || project.len() > 300 || project.contains('\0') {
                return Err("Escribe un nombre de proyecto válido.".into());
            }
            let profile = env::var_os("USERPROFILE").map(PathBuf::from).ok_or("No se encontró el perfil de Windows.")?;
            let root = profile.join("Documents/Codex/Cerebro");
            let mut cmd = command(profile.join("AppData/Local/Programs/Python/Python312/python.exe"));
            cmd.env("PYTHONIOENCODING", "utf-8").current_dir(&root)
                .arg(root.join("gestionar.py")).args(["retomar", "--", project]);
            run(cmd, String::new(), 20)
        }
        _ => Err("Operación desconocida.".into()),
    }
}

fn respond(mut stream: TcpStream, status: &str, content_type: &str, body: &str) -> io::Result<()> {
    write!(stream, "HTTP/1.1 {status}\r\nContent-Type: {content_type}; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'\r\n\r\n",
        body.len())?;
    stream.write_all(body.as_bytes())
}

fn serve(mut stream: TcpStream, app: &App) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(8)))?;
    let mut request = BufReader::new(&mut stream);
    let mut line = String::new();
    request.read_line(&mut line)?;
    let mut request_line = line.split_whitespace();
    let method = request_line.next().unwrap_or("").to_owned();
    let path = request_line.next().unwrap_or("").to_owned();
    let mut headers = std::collections::HashMap::new();
    let mut header_size = line.len();
    loop {
        line.clear();
        let read = request.read_line(&mut line)?;
        if read == 0 || line == "\r\n" { break; }
        header_size += read;
        if header_size > 16_384 { return Err(io::Error::other("Cabecera demasiado larga.")); }
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let text = "text/plain";
    let header = |key: &str| headers.get(key).map(String::as_str).unwrap_or("");
    if header("host") != HOST { return respond(stream, "403 Forbidden", text, "Host no válido."); }
    if method == "GET" && path == "/" {
        return respond(stream, "200 OK", "text/html", &PAGE.replace("__SESSION_TOKEN__", &app.token));
    }
    if path == "/puente-health" && method == "GET" {
        return respond(stream, "200 OK", text, "Puente-Rust-Windows");
    }
    if header("x-puente-session") != app.token || (!header("origin").is_empty() && header("origin") != local_url()) {
        return respond(stream, "403 Forbidden", text, "Vuelve a abrir Puente.");
    }
    let result: Answer = match (method.as_str(), path.as_str()) {
        ("GET", "/state") => {
            let _guard = app.board.lock().unwrap();
            match fs::read_to_string(app.directory.join("tareas.json")) {
                Ok(state) => Ok(state),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok("[]".into()),
                Err(error) => Err(error.to_string()),
            }
        }
        ("POST", route) => {
            let length = header("content-length").parse::<usize>().unwrap_or(0);
            if length > MAX_BODY { return respond(stream, "413 Content Too Large", text, "Se alcanzó el tamaño máximo local."); }
            let mut body = vec![0; length];
            request.read_exact(&mut body)?;
            let body = String::from_utf8(body).map_err(io::Error::other)?;
            if route == "/state" {
                let _guard = app.board.lock().unwrap();
                let temporary = app.directory.join("tareas.tmp");
                fs::write(&temporary, body).and_then(|_| fs::rename(&temporary, app.directory.join("tareas.json")))
                    .map(|_| "Guardado".into()).map_err(|e| e.to_string())
            } else {
                execute(app, route, header("x-model"), header("x-puente-project"), body)
            }
        }
        _ => return respond(stream, "404 Not Found", text, "Ruta desconocida."),
    };
    match result {
        Ok(body) => respond(stream, "200 OK", text, &body),
        Err(error) => respond(stream, "400 Bad Request", text, &error),
    }
}

fn open_panel() {
    let _ = Command::new("rundll32.exe").creation_flags(HIDDEN)
        .arg("url.dll,FileProtocolHandler").arg(local_url()).spawn();
}

fn running() -> bool {
    let Ok(mut stream) = TcpStream::connect(HOST) else { return false; };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut response = String::new();
    write!(stream, "GET /puente-health HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n").is_ok()
        && stream.read_to_string(&mut response).is_ok() && response.ends_with("Puente-Rust-Windows")
}

fn start() -> io::Result<()> {
    let address: std::net::SocketAddr = HOST.parse().map_err(io::Error::other)?;
    if !address.ip().is_loopback() { return Err(io::Error::other("Puente requiere una dirección local.")); }
    let listener = match TcpListener::bind(address) {
        Ok(listener) => listener,
        Err(_) if running() => {
            if !env::args().any(|arg| arg == "--no-browser") { open_panel(); }
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let root = env::var_os("LOCALAPPDATA").ok_or_else(|| io::Error::other("No se encontró AppData local."))?;
    let directory = PathBuf::from(root).join(option_env!("PUENTE_DATA_SUBDIR").unwrap_or("PuenteLocal"));
    fs::create_dir_all(&directory)?;
    let app = Arc::new(App { token: nonce()?, directory, board: Mutex::new(()), turn: Mutex::new(()) });
    if !env::args().any(|arg| arg == "--no-browser") { open_panel(); }
    for stream in listener.incoming().flatten() {
        let app = app.clone();
        thread::spawn(move || { let _ = serve(stream, &app); });
    }
    Ok(())
}

fn main() {
    if let Err(error) = start() {
        let text: Vec<u16> = format!("Puente no pudo iniciar.\n{error}\0").encode_utf16().collect();
        let title: Vec<u16> = "Puente\0".encode_utf16().collect();
        unsafe { MessageBoxW(0, text.as_ptr(), title.as_ptr(), 0x10); }
    }
}
