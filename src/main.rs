mod config;
mod download;
mod fairplay;
mod fairplay_mp4;
mod flac;
mod netease;
mod upload;
mod wrapper;
mod wrapper_install;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use config::{Codec, Config};
use download::Download;
use ntex::{
    SharedCfg,
    client::{Client, ClientConfig},
    http::StatusCode,
    rt::{
        signals::{Signal, signal},
        spawn_blocking,
    },
    time::sleep,
    util::{Counter, Either, select},
    web::{self, App, AppState, HttpResponse, HttpServer},
};
use serde::Serialize;
use std::{
    fmt::Display,
    fs::File,
    io::{self, BufRead, IsTerminal, Write},
    net::SocketAddr,
    num::NonZeroUsize,
    path::PathBuf,
    process::ExitCode,
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use url::Url;

#[derive(Parser)]
#[command(version)]
struct Cli {
    #[arg(
        long,
        global = true,
        help = "Configuration file (defaults to ~/.config/amdl/config.toml)."
    )]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(subcommand, about = "Sign in to NetEase Cloud Music.")]
    Netease(NeteaseCommand),
    #[command(subcommand, about = "Manage the local Apple Music runtime.")]
    Wrapper(WrapperCommand),
    #[command(about = "Download a song or an album through the configured Apple Music wrapper.")]
    Download {
        url: Box<str>,
        #[arg(
            long,
            value_enum,
            help = "Override the configured fallback audio codec."
        )]
        codec: Option<Codec>,
    },
    #[command(about = "Serve the download API.")]
    Serve {
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: SocketAddr,
    },
}

#[derive(Subcommand)]
enum NeteaseCommand {
    #[command(about = "Sign in using a QR code.")]
    Login,
}

#[derive(Subcommand)]
enum WrapperCommand {
    #[command(about = "Download the local runtime or use an existing ZIP.")]
    Install {
        #[arg(long)]
        archive: Option<PathBuf>,
    },
    #[command(about = "Sign in to the configured local runtime.")]
    Login { username: Box<str> },
    #[command(about = "Start the local wrapper and read Apple Music links from stdin.")]
    Run {
        #[arg(
            long,
            value_enum,
            help = "Override the configured fallback audio codec in this session."
        )]
        codec: Option<Codec>,
        #[arg(
            long,
            help = "Run the wrapper service in the foreground without reading links."
        )]
        no_repl: bool,
    },
    #[command(about = "Query the runtime's session status.")]
    Status,
}

struct Api {
    config: Arc<Config>,
    base: Arc<Result<Url>>,
    client: Client,
    jobs: Counter,
}

type ApiState = AppState<Rc<Api>>;

fn api_error(code: StatusCode, error: impl Display) -> HttpResponse {
    #[derive(Serialize)]
    struct ErrorBody {
        error: String,
    }
    HttpResponse::builder(code).json(&ErrorBody {
        error: error.to_string(),
    })
}

async fn wrapper_status(api: &ApiState, _: ()) -> HttpResponse {
    let result = match api.base.as_ref() {
        Ok(base) => wrapper::status(base, &api.client).await,
        Err(error) => return api_error(StatusCode::BAD_GATEWAY, format_args!("{error:#}")),
    };
    match result {
        Ok(Some(status)) => HttpResponse::Ok()
            .header("Cache-Control", "no-store")
            .json(&status),
        Ok(None) => api_error(
            StatusCode::BAD_GATEWAY,
            "No wrapper service is listening at the configured address",
        ),
        Err(error) => api_error(StatusCode::BAD_GATEWAY, format_args!("{error:#}")),
    }
}

async fn create(api: &ApiState, _: (), request: web::types::Json<Download>) -> HttpResponse {
    let source = match download::source(&request.url) {
        Ok(source) => source,
        Err(error) => return api_error(StatusCode::BAD_REQUEST, error),
    };
    let base = match api.base.as_ref() {
        Ok(base) => base,
        Err(error) => return api_error(StatusCode::BAD_GATEWAY, format_args!("{error:#}")),
    };
    let _slot = api.jobs.clone().acquire().await;
    match download::run(&api.config, &api.client, base, source, request.codec).await {
        Ok(output) => HttpResponse::Created().json(&output),
        Err(error) => api_error(StatusCode::BAD_GATEWAY, format_args!("{error:#}")),
    }
}

fn http_client(concurrency: NonZeroUsize) -> Client {
    Client::with_config(ClientConfig::new().set_h1_connection_limit(concurrency.get()))
}

async fn download_and_print(
    config: &Config,
    client: &Client,
    base: &Url,
    source: download::Source,
    codec: Option<Codec>,
) -> Result<()> {
    let output = download::run(config, client, base, source, codec).await?;
    let paths = match &output {
        download::Output::Song { path } => std::slice::from_ref(path),
        download::Output::Album { paths } => paths,
    };
    for path in paths {
        println!("{}", path.display());
    }
    Ok(())
}

async fn read_links(
    config: &Config,
    client: &Client,
    base: &Url,
    codec: Option<Codec>,
    mut log: &File,
) -> Result<()> {
    let show_prompt = io::stdin().is_terminal();
    if show_prompt {
        eprintln!("Enter Apple Music links separated by spaces. Type exit to quit.");
    }
    let mut line = Vec::new();
    loop {
        if show_prompt {
            eprint!("amdl> ");
        }
        line.clear();
        loop {
            let (buffer, result) = spawn_blocking(move || {
                let result = io::stdin().lock().read_until(b'\n', &mut line);
                (line, result)
            })
            .await?;
            line = buffer;
            match result {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    sleep(Duration::from_millis(50)).await;
                }
                result => {
                    result.context("cannot read stdin")?;
                    break;
                }
            }
        }
        let input = std::str::from_utf8(&line).context("stdin is not valid UTF-8")?;
        if input.trim() == "exit" {
            return Ok(());
        }
        for url in input.split_whitespace() {
            let result = match download::source(url) {
                Ok(source) => download_and_print(config, client, base, source, codec).await,
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                log.write_all(format!("{url}: {error:#}\n").as_bytes())?;
            }
        }
    }
}

async fn shutdown_signal() -> Result<()> {
    loop {
        let signals = signal().await.context("signal handler stopped")?;
        if signals
            .iter()
            .any(|sig| matches!(sig, Signal::Int | Signal::Term))
        {
            return Ok(());
        }
    }
}

async fn wrapper_repl(
    config: &Config,
    client: &Client,
    codec: Option<Codec>,
    log: &File,
) -> Result<()> {
    let base = wrapper::url(config)?;
    let mut runtime = match select(
        shutdown_signal(),
        wrapper::Managed::interactive(config, &base, client, log),
    )
    .await
    {
        Either::Left(result) => return result,
        Either::Right(runtime) => runtime?,
    };
    let repl = select(
        runtime.wait_for_exit(),
        read_links(config, client, &base, codec, log),
    );
    let result = select(shutdown_signal(), async { repl.await.into_inner() })
        .await
        .into_inner();
    runtime.close().await;
    result
}

async fn serve(config: Config, base: Arc<Result<Url>>, listen: SocketAddr) -> Result<()> {
    let config = Arc::new(config);
    HttpServer::new(async move |_| {
        let api = AppState::new(Rc::new(Api {
            config: config.clone(),
            base: base.clone(),
            client: http_client(config.download_concurrency),
            jobs: Counter::new(2),
        }));
        App::<ApiState>::new()
            .route(
                "/api/v1/wrapper/status",
                web::get().to_with_state(wrapper_status),
            )
            .route("/api/v1/downloads", web::post().to_with_state(create))
            .build_with(api)
    })
    .workers(1)
    .bind(listen, SharedCfg::new("amdl"))?
    .run()
    .await?;
    Ok(())
}

fn main() -> Result<ExitCode> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == upload::WORKER_ARG)
    {
        upload::run()?;
        return Ok(ExitCode::SUCCESS);
    }
    run()
}

#[ntex::main(signals = true, thread_pool = 8)]
async fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let config = Config::load(cli.config.as_deref())?;
    let client = http_client(config.download_concurrency);
    match cli.command {
        Command::Netease(NeteaseCommand::Login) => netease::login(&client).await?,
        Command::Wrapper(command) => match command {
            WrapperCommand::Install { archive } => {
                let launcher = wrapper_install::install(
                    archive.as_deref(),
                    config.download_concurrency,
                    &client,
                )
                .await?;
                println!("{}", launcher.display());
            }
            WrapperCommand::Login { username } => {
                wrapper::login(&config, &client, &username).await?
            }
            WrapperCommand::Run { codec, no_repl } => {
                if no_repl {
                    wrapper::run(&config, &wrapper::url(&config)?, &client).await?;
                } else {
                    let mut log = Config::open_log()?;
                    if let Err(error) = wrapper_repl(&config, &client, codec, &log).await {
                        log.write_all(format!("{error:#}\n").as_bytes())?;
                        return Ok(ExitCode::FAILURE);
                    }
                }
            }
            WrapperCommand::Status => {
                if let Some(status) = wrapper::status(&wrapper::url(&config)?, &client).await? {
                    println!("{}", sonic_rs::to_string(&status)?);
                } else {
                    println!(
                        "No wrapper service is listening at the configured address. For a local wrapper, run `amdl wrapper run`."
                    );
                }
            }
        },
        Command::Download { url, codec } => {
            let source = download::source(&url)?;
            let base = wrapper::url(&config);
            let runtime = wrapper::Managed::start(&config, &base, &client).await?;
            let result = download_and_print(&config, &client, &base?, source, codec).await;
            runtime.close().await;
            result?;
        }
        Command::Serve { listen } => {
            let base = Arc::new(wrapper::url(&config));
            let runtime = wrapper::Managed::start(&config, &base, &client).await?;
            let result = serve(config, base, listen).await;
            runtime.close().await;
            result?;
        }
    }
    Ok(ExitCode::SUCCESS)
}
