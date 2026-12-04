use std::{
    cell::{LazyCell, OnceCell},
    collections::{BTreeMap, HashMap},
    env,
    fmt::Debug,
    fs::{self, File},
    io::{BufRead, BufReader, ErrorKind, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Sender},
    },
    thread,
};

use anyhow::{Context as _, Error, Result, anyhow, bail, ensure};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use jiff::Timestamp;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use ureq::{
    Agent, Body, RequestBuilder, SendBody,
    config::Config,
    http::{HeaderMap, HeaderValue, Request, Response, StatusCode, header},
    middleware::MiddlewareNext,
    typestate::WithBody,
};

#[derive(Default)]
struct Context {
    base_dir: OnceCell<PathBuf>,
    cache_dir: LazyCell<Arc<PathBuf>>,
    token: OnceCell<String>,
    local: OnceCell<Local>,
    remote: OnceCell<Remote>,
    http: OnceCell<Agent>,
}

impl Context {
    fn new() -> Self {
        Self {
            cache_dir: LazyCell::new(|| {
                let cache_dir = PathBuf::from(
                    dotenvy::var("CACHE_DIRECTORY").unwrap_or_else(|_| String::from("cache")),
                );
                fs::create_dir_all(&cache_dir).expect("failed to create the cache directory");
                Arc::new(cache_dir)
            }),
            ..Default::default()
        }
    }

    fn base_dir(&self) -> &Path {
        self.base_dir.get_or_init(|| {
            PathBuf::from(dotenvy::var("STATE_DIRECTORY").unwrap_or_default()).join("repos")
        })
    }

    fn token(&self) -> &str {
        self.token
            .get_or_init(|| dotenvy::var("TOKEN").expect("failed to read env `TOKEN`"))
    }

    fn local(&self) -> &Local {
        self.local
            .get_or_init(|| Local::new(self.base_dir()).expect("failed to initialize `local`"))
    }

    fn remote(&self) -> &Remote {
        self.remote
            .get_or_init(|| Remote::new(self.http()).expect("failed to initialize `remote`"))
    }

    fn http(&self) -> &Agent {
        self.http.get_or_init(|| {
            let mut headers = HeaderMap::with_capacity(2);
            headers.insert(
                header::AUTHORIZATION,
                HeaderValue::try_from(format!("Bearer {}", self.token())).expect("invalid token"),
            );
            headers.insert(
                "X-GitHub-Api-Version",
                HeaderValue::from_static("2026-03-10"),
            );
            let cache_dir = self.cache_dir.clone();
            let no_cache_err =
                "The HTTP request returned `304 Not Modified`, but the cache body read failed.";

            Agent::new_with_config(
                Config::builder()
                    .user_agent("github-backup")
                    .accept("application/vnd.github+json")
                    .middleware(move |mut req: Request<SendBody>, next: MiddlewareNext| {
                        *req.headers_mut() = headers.clone();

                        let cache_path = cache_dir.join(
                            URL_SAFE_NO_PAD.encode(req.uri().path_and_query().unwrap().as_str()),
                        );
                        let cache_body = File::open(&cache_path).ok().and_then(|cache| {
                            let file = BufReader::new(cache);
                            let mut lines = file.lines();
                            if let Some(Ok(etag)) = lines.next()
                                && let Ok(etag) = HeaderValue::try_from(etag)
                                && let Some(Ok(cache_body)) = lines.next()
                            {
                                req.headers_mut().insert(header::IF_NONE_MATCH, etag);
                                Some(cache_body)
                            } else {
                                None
                            }
                        });
                        let res = next.handle(req)?;

                        if res.status() == StatusCode::NOT_MODIFIED {
                            return if let Some(cache_body) = cache_body {
                                Ok(Response::builder().body(Body::builder().data(cache_body))?)
                            } else {
                                Err(ureq::Error::Other(
                                    anyhow!(no_cache_err).into_boxed_dyn_error(),
                                ))
                            };
                        }

                        let (Some(etag), Ok(mut cache)) = (
                            res.headers().get(header::ETAG).cloned(),
                            File::create(cache_path),
                        ) else {
                            return Ok(res);
                        };
                        let (parts, mut body) = res.into_parts();
                        let data = body.read_to_vec()?;
                        _ = cache
                            .write_all(etag.as_bytes())
                            .and_then(|_| cache.write_all(b"\n"))
                            .and_then(|_| cache.write_all(&data));

                        let mut body_builder = Body::builder();
                        if let Some(mime_type) = body.mime_type() {
                            body_builder = body_builder.mime_type(mime_type);
                        }
                        if let Some(charset) = body.charset() {
                            body_builder = body_builder.charset(charset);
                        }
                        Ok(Response::from_parts(parts, body_builder.data(data)))
                    })
                    .build(),
            )
        })
    }

    fn graphql(token: &str) -> RequestBuilder<WithBody> {
        ureq::post("https://api.github.com/graphql").header(
            header::AUTHORIZATION,
            HeaderValue::try_from(format!("Bearer {}", token)).expect("invalid token"),
        )
    }
}

#[rustfmt::skip]
macro_rules! version { () => { env!("CARGO_PKG_VERSION") }; }
const HELP_MESSAGE: &str = concat!("GitHub Backup ", version!(), "\n
If there are no arguments, a backup operation will be performed.
  -l, --list [repo name]/[owner name/repo name]      list the information of one or all local repositories
  -r, --remote [repo name]/[owner name/repo name]    list the information of one or all remote repositories
  -v, --version                                      print the programme version
  -h, --help                                         print this help message");

fn main() -> Result<()> {
    let ctx = Context::new();
    let args = env::args().collect::<Vec<_>>();
    if args.len() > 1 {
        match args[1].as_str() {
            "-l" | "--list" => match args.len() {
                3 => list_repo(&ctx, &args[2])?,
                2 => {
                    for (name, commit) in list_all_repos(&ctx)? {
                        println!("{name} {commit}");
                    }
                }
                _ => eprintln!("Too many arguments. Try `--help` for more information."),
            },
            "-r" | "--remote" => match args.len() {
                3 => list_remote_repo(&ctx, &args[2])?,
                2 => {
                    for (name, commit) in list_all_remote(&ctx)? {
                        println!("{name} {commit}");
                    }
                }
                _ => eprintln!("Too many arguments. Try `--help` for more information."),
            },
            "-d" | "--diff" => diff(&ctx)?,
            "-v" | "--version" => println!("GitHub Backup {}", version!()),
            "-h" | "--help" => println!("{HELP_MESSAGE}"),
            _ => eprintln!("invalid arguments\n\n{HELP_MESSAGE}"),
        }
    } else {
        backup(&ctx)?;
    }

    if let Some(remote) = ctx.remote.into_inner() {
        let cache = remote
            .0
            .into_values()
            .flat_map(|repos| {
                repos
                    .into_values()
                    .map(|repo| (repo.full_name, repo.pushed_at))
            })
            .collect::<HashMap<_, _>>();
        fs::write(
            ctx.cache_dir.join("remote.json"),
            serde_json::to_vec(&cache)?,
        )?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct User {
    login: String,
}

#[derive(Clone, Debug, Deserialize)]
struct RemoteRepo {
    name: String,
    full_name: String,
    #[serde(deserialize_with = "deserialize_owner")]
    owner: String,
    pushed_at: String,
    clone_url: String,
}

#[derive(Debug, Deserialize)]
struct CommitMeta {
    sha: String,
    commit: Commit,
}

#[derive(Debug, Deserialize)]
struct Commit {
    author: Author,
    message: String,
}

#[derive(Debug, Deserialize)]
struct Author {
    name: String,
    email: String,
    date: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LRepo {
    name_with_owner: String,
    object: LCommit,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LCommit {
    abbreviated_oid: String,
    author: LAuthor,
    message_headline: String,
}

#[derive(Debug, Deserialize)]
struct LAuthor {
    date: Timestamp,
    name: String,
}

fn deserialize_owner<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    User::deserialize(deserializer).map(|x| x.login)
}

fn backup(ctx: &Context) -> Result<()> {
    let base_dir = ctx.base_dir();
    let token = ctx.token();
    let local = ctx.local();

    for owner in ctx.remote().0.keys() {
        fs::create_dir_all(base_dir.join(owner))?;
    }

    let repos = find_updated_repos(ctx);
    Task::scope(repos.len().min(8), |scope| {
        for RemoteRepo {
            name,
            full_name,
            owner,
            clone_url,
            ..
        } in repos
        {
            scope.run(move || {
                let repo_path = base_dir.join(format!("{full_name}.git"));
                let is_new = local.query_by_full_name(owner, name).is_none();

                let mut command = Command::new("git");
                if is_new {
                    command
                        .arg("clone")
                        .arg("--mirror")
                        .arg("-c")
                        .arg(format!(
                            "http.https://github.com/.extraHeader=Authorization: Basic {}",
                            STANDARD.encode(token),
                        ))
                        .arg(clone_url)
                        .arg(&repo_path);
                } else {
                    command
                        .arg("remote")
                        .arg("update")
                        .arg("--prune")
                        .current_dir(&repo_path);
                }

                let output = command.output().with_context(|| {
                    format!("failed to spawn `git` when backing up `{full_name}`")
                })?;
                ensure!(
                    output.status.success(),
                    "failed to back up `{full_name}`\n  {}\n  stderr:\n{}",
                    output.status,
                    indent(String::from_utf8_lossy_owned(output.stderr).trim(), "    "),
                );
                Ok(())
            });
        }
    })?;

    for (owner, repos) in &local.0 {
        if !ctx.remote().0.contains_key(owner) {
            fs::remove_dir_all(base_dir.join(owner))?;
            continue;
        }
        let remote_repos = ctx.remote().0.get(owner).unwrap();
        for (repo_name, repo) in repos {
            if !remote_repos.contains_key(repo_name) {
                fs::remove_dir_all(&repo.path)?;
            }
        }
    }

    Ok(())
}

fn list_repo(ctx: &Context, repo_name: &str) -> Result<()> {
    let parts = repo_name.split('/').collect::<Vec<_>>();
    match parts.len() {
        2 => {
            let Some(repo) = ctx.local().query_by_full_name(parts[0], parts[1]) else {
                bail!("`{repo_name}` not found");
            };
            let output = Command::new("git")
                .current_dir(&repo.path)
                .arg("log")
                .arg("-1")
                .output()?;
            ensure!(
                output.stderr.is_empty(),
                "Encounter error on `git` when listing `{repo_name}`: {}",
                String::from_utf8_lossy_owned(output.stderr),
            );
            ensure!(
                output.status.success(),
                "Encounter error on `git` when listing `{repo_name}`: `git` exited unexpectedly with {}",
                output.status,
            );
            print!("{}", String::from_utf8_lossy_owned(output.stdout));
        }
        1 => {
            let repos = ctx.local().query_by_name(repo_name);
            ensure!(!repos.is_empty(), "`{repo_name}` not found");
            for repo in repos {
                let output = Command::new("git")
                    .current_dir(&repo.path)
                    .arg("log")
                    .arg("-1")
                    .arg("--pretty=[%h] %an; %ar: %s")
                    .output()?;
                ensure!(
                    output.stderr.is_empty(),
                    "Encounter error on `git` when listing `{repo_name}`: {}",
                    String::from_utf8_lossy_owned(output.stderr),
                );
                ensure!(
                    output.status.success(),
                    "Encounter error on `git` when listing `{repo_name}`: `git` exited unexpectedly with {}",
                    output.status,
                );
                print!(
                    "{} {}",
                    repo.full_name,
                    String::from_utf8_lossy_owned(output.stdout),
                );
            }
        }
        _ => bail!("invalid repository name: `{repo_name}`"),
    }
    Ok(())
}

fn list_all_repos(ctx: &Context) -> Result<Vec<(&str, String)>> {
    let repos = ctx.local().flat_sorted();
    let result = Task::scope(repos.len().min(8), |scope| {
        for repo in &repos {
            scope.run(|| {
                let output = Command::new("git")
                    .current_dir(&repo.path)
                    .arg("log")
                    .arg("-1")
                    .arg("--pretty=format:[%h] %an; %ar: %s")
                    .output()?;
                ensure!(
                    output.status.success() && output.stderr.is_empty(),
                    "failed to list `{}`\n  {}\n  stderr:\n{}",
                    repo.full_name,
                    output.status,
                    indent(String::from_utf8_lossy_owned(output.stderr).trim(), "    "),
                );
                Ok(String::from_utf8_lossy_owned(output.stdout))
            });
        }
    })?;
    Ok(repos
        .into_iter()
        .map(|repo| repo.full_name.as_str())
        .zip(result)
        .collect())
}

fn list_remote_repo(ctx: &Context, repo_name: &str) -> Result<()> {
    let n = repo_name.chars().filter(|&c| c == '/').count();
    match n {
        1 => {
            let CommitMeta {
                sha,
                commit:
                    Commit {
                        author: Author { name, email, date },
                        message,
                    },
            } = ctx
                .http()
                .get(format!("https://api.github.com/repos/{repo_name}/commits"))
                .query("per_page", "1")
                .call()?
                .body_mut()
                .read_json::<[CommitMeta; 1]>()?
                .into_iter()
                .next()
                .unwrap();
            println!(
                "commit {sha}
Author: {name} <{email}>
Date:   {date}\n"
            );
            for line in message.lines() {
                println!("    {line}");
            }
        }
        0 => {
            let token = ctx.token();
            let repos = ctx.remote().query_by_name(repo_name);
            let query = r#"query($owner: String!, $name: String!) {
                repository(owner: $owner, name: $name) {
                    nameWithOwner
                    object(expression: "HEAD") {
                        ... on Commit { abbreviatedOid author { date name } messageHeadline }
                    }
                }
            }"#;
            let latest_commits = Task::scope(repos.len().min(8), |scope| {
                for repo in &repos {
                    scope.run(move || {
                        let res = Context::graphql(token)
                            .send_json(json!({
                                "query": query,
                                "variables": { "owner": repo.owner, "name": repo.name },
                            }))?
                            .body_mut()
                            .read_json::<Value>()?;
                        Ok(serde_json::from_value::<LRepo>(
                            res.pointer("/data/repository")
                                .with_context(|| format!("invalid format: {res}"))?
                                .clone(),
                        )?)
                    });
                }
            })?;
            for LRepo {
                name_with_owner,
                object:
                    LCommit {
                        abbreviated_oid,
                        author,
                        message_headline,
                    },
            } in latest_commits
            {
                println!(
                    "{name_with_owner} [{abbreviated_oid}] {}; {}: {message_headline}",
                    author.name,
                    to_relative(author.date),
                );
            }
        }
        _ => todo!(),
    }
    Ok(())
}

fn list_all_remote(ctx: &Context) -> Result<Vec<(String, String)>> {
    let query = r#"query($cursor: String) {
        viewer {
            repositories(
                after: $cursor
                first: 100
                ownerAffiliations: [OWNER, COLLABORATOR, ORGANIZATION_MEMBER]
            ) {
                nodes {
                    nameWithOwner
                    object(expression: "HEAD") {
                        ... on Commit { abbreviatedOid author { date name } messageHeadline }
                    }
                }
                pageInfo { endCursor }
                totalCount
            }
        }
    }"#;
    let mut repos = vec![];
    let mut cursor = None;
    let mut total = None;
    loop {
        let res = Context::graphql(ctx.token())
            .send_json(json!({ "query": query, "variables": { "cursor": cursor } }))?
            .body_mut()
            .read_json::<Value>()?;

        repos.append(&mut serde_json::from_value::<Vec<LRepo>>(
            res.pointer("/data/viewer/repositories/nodes")
                .with_context(|| format!("invalid format (nodes): {res}"))?
                .clone(),
        )?);

        if total.is_none() {
            total = Some(
                res.pointer("/data/viewer/repositories/totalCount")
                    .and_then(|x| x.as_i64())
                    .with_context(|| format!("invalid format (totalCount): {res}"))?,
            );
        }
        cursor = res
            .pointer("/data/viewer/repositories/pageInfo/endCursor")
            .and_then(|x| x.as_str().map(|x| x.to_owned()));
        if total.is_some_and(|total| total as usize == repos.len()) || cursor.is_none() {
            break;
        }
    }
    repos.sort_by(|a, b| a.name_with_owner.cmp(&b.name_with_owner));
    Ok(repos
        .into_iter()
        .map(
            |LRepo {
                 name_with_owner,
                 object:
                     LCommit {
                         abbreviated_oid,
                         author,
                         message_headline,
                     },
             }| {
                (
                    name_with_owner,
                    format!(
                        "[{abbreviated_oid}] {}; {}: {message_headline}",
                        author.name,
                        to_relative(author.date),
                    ),
                )
            },
        )
        .collect())
}

fn diff(ctx: &Context) -> Result<()> {
    let local: Vec<(&str, String)> = list_all_repos(ctx)?;
    let remote = list_all_remote(ctx)?;

    let mut repos = BTreeMap::new();
    for (name, commit) in &local {
        repos.entry(*name).or_insert(("", "")).0 = commit
    }
    for (name, commit) in &remote {
        repos.entry(name).or_insert(("", "")).1 = commit
    }

    let name_column_width = repos.keys().map(|name| name.len()).max().unwrap();
    let local_column_width = local.iter().map(|(_, commit)| commit.len()).max().unwrap();
    let remote_column_width = remote.iter().map(|(_, commit)| commit.len()).max().unwrap();

    println!(
        "+{}+{}+{}+",
        "-".repeat(name_column_width + 2),
        "-".repeat(local_column_width + 2),
        "-".repeat(remote_column_width + 2),
    );
    println!(
        "| {:name_column_width$} | {:local_column_width$} | {:remote_column_width$} |",
        "Name", "Local", "Remote",
    );
    println!(
        "+{}+{}+{}+",
        "-".repeat(name_column_width + 2),
        "-".repeat(local_column_width + 2),
        "-".repeat(remote_column_width + 2),
    );
    for (name, (local, remote)) in repos {
        println!(
            "| {name:name_column_width$} | {local:local_column_width$} | {remote:remote_column_width$} |",
        );
    }
    println!(
        "+{}+{}+{}+",
        "-".repeat(name_column_width + 2),
        "-".repeat(local_column_width + 2),
        "-".repeat(remote_column_width + 2),
    );
    Ok(())
}

struct Local(HashMap<String, HashMap<String, LocalRepo>>);

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct LocalRepo {
    path: PathBuf,
    full_name: String,
}

impl Local {
    fn new(base_dir: &Path) -> Result<Self> {
        let mut repos = HashMap::new();
        let base_dir = match fs::read_dir(base_dir) {
            Ok(x) => x,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self(HashMap::new())),
            Err(e) => return Err(Error::new(e)),
        };
        for owner in base_dir {
            let owner = owner?;
            let owner_name = owner
                .file_name()
                .into_string()
                .map_err(|e| anyhow!("invalid owner directory name: {}", e.display()))?;
            let mut owner_repos = HashMap::new();
            for repo in fs::read_dir(owner.path())? {
                let repo = repo?;
                let repo_name = repo
                    .file_name()
                    .into_string()
                    .map_err(|e| anyhow!("invalid repo directory name: {}", e.display()))?
                    .trim_suffix(".git")
                    .to_owned();
                let full_name = format!("{owner_name}/{repo_name}");
                owner_repos.insert(
                    repo_name,
                    LocalRepo {
                        path: repo.path(),
                        full_name,
                    },
                );
            }
            repos.insert(owner_name, owner_repos);
        }
        Ok(Self(repos))
    }

    fn query_by_full_name(&self, owner: &str, repo: &str) -> Option<&LocalRepo> {
        self.0.get(owner).and_then(|repos| repos.get(repo))
    }

    fn query_by_name(&self, repo_name: &str) -> Vec<&LocalRepo> {
        self.0
            .values()
            .flat_map(|repos| {
                repos
                    .iter()
                    .filter(|&(name, _)| name == repo_name)
                    .map(|(_, repo)| repo)
            })
            .collect()
    }

    fn flat_sorted(&self) -> Vec<&LocalRepo> {
        let mut repos = self
            .0
            .values()
            .flat_map(|repos| repos.values())
            .collect::<Vec<_>>();
        repos.sort();
        repos
    }
}

struct Remote(HashMap<String, HashMap<String, RemoteRepo>>);

impl Remote {
    fn new(http: &Agent) -> Result<Self> {
        let get_user_repos = |page: usize| {
            move || {
                let mut res = http
                    .get("https://api.github.com/user/repos")
                    .query("per_page", "100")
                    .query("page", page.to_string())
                    .call()?;
                Ok((
                    res.body_mut().read_json::<Vec<RemoteRepo>>()?,
                    Self::get_last_page(res.headers().get("link")),
                ))
            }
        };

        let (mut repos, last_page) = get_user_repos(1)()?;
        if last_page > 1 {
            let result = Task::scope((last_page - 1).min(8), |scope| {
                for page in 2..=last_page {
                    scope.run(get_user_repos(page));
                }
            })?;
            repos.extend(result.into_iter().flat_map(|(repos, _)| repos));
        }

        let mut owners = HashMap::new();
        for repo in repos {
            owners
                .entry(repo.owner.clone())
                .or_insert_with(HashMap::new)
                .insert(repo.name.clone(), repo);
        }
        Ok(Self(owners))
    }

    fn query_by_name(&self, repo_name: &str) -> Vec<&RemoteRepo> {
        self.0
            .values()
            .flat_map(|repos| repos.values().filter(|repo| repo.name == repo_name))
            .collect()
    }

    fn flat(&self) -> Vec<&RemoteRepo> {
        self.0.values().flat_map(|owner| owner.values()).collect()
    }

    fn get_last_page(link: Option<&HeaderValue>) -> usize {
        if let Some(link) = link
            && let Ok(link) = link.to_str()
        {
            for item in link.split(", ") {
                let mut item = item.split("; ");
                let url = item.next().map(|url| &url[1..url.len() - 1]);
                let rel = item.next().map(|rel| &rel[5..rel.len() - 1]);
                if let Some(url) = url
                    && let Some(rel) = rel
                    && rel == "last"
                    && let Some(page) = url.split("page=").last()
                    && let Ok(page) = page.parse()
                {
                    return page;
                }
            }
        }
        0
    }
}

struct Task<'scope, T: 'scope> {
    tx: Sender<TaskPayload<'scope, T>>,
    i: AtomicUsize,
}

type TaskPayload<'scope, T> = (usize, Box<dyn FnOnce() -> Result<T> + Send + 'scope>);

struct TaskResult<T>(usize, T);

impl<T> Eq for TaskResult<T> {}

impl<T> Ord for TaskResult<T> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}

impl<T> PartialOrd for TaskResult<T> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> PartialEq for TaskResult<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<'scope, T: Send> Task<'scope, T> {
    fn scope(n: usize, f: impl for<'s> FnOnce(&'s Self)) -> Result<Vec<T>> {
        let (tx, rx) = mpsc::channel::<TaskPayload<T>>();
        let rx = Mutex::new(rx);
        let err = OnceLock::new();
        let results = Mutex::new(vec![]);

        thread::scope(|scope| {
            let mut workers = vec![];
            for _ in 0..n {
                workers.push(scope.spawn(|| {
                    loop {
                        let Ok((i, task)) = rx.lock().unwrap().recv() else {
                            return;
                        };
                        if err.get().is_some() {
                            return;
                        }
                        match task() {
                            Ok(result) => results.lock().unwrap().push(TaskResult(i, result)),
                            Err(e) => _ = err.set(e),
                        }
                    }
                }));
            }

            let task_scope = Self {
                tx,
                i: AtomicUsize::new(0),
            };
            f(&task_scope);
            drop(task_scope.tx);

            for worker in workers {
                worker.join().unwrap();
            }
        });

        if let Some(e) = err.into_inner() {
            return Err(e);
        }
        let mut results = results.into_inner().unwrap();
        results.sort();
        Ok(results.into_iter().map(|x| x.1).collect())
    }

    fn run(&self, f: impl FnOnce() -> Result<T> + Send + 'scope) {
        self.tx
            .send((self.i.fetch_add(1, Ordering::Relaxed), Box::new(f)))
            .unwrap();
    }
}

fn indent(s: &str, prefix: &str) -> String {
    s.lines()
        .map(|line| format!("{prefix}{line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn find_updated_repos(ctx: &Context) -> Vec<&RemoteRepo> {
    let new = ctx.remote().flat();
    let Ok(old) = File::open(ctx.cache_dir.join("remote.json")) else {
        return new;
    };
    let Ok(old) = serde_json::from_reader::<_, HashMap<String, String>>(old) else {
        return new;
    };
    new.into_iter()
        .filter(|repo| {
            let old = old.get(&repo.full_name);
            old.is_none() || old.is_some_and(|old_push_time| &repo.pushed_at > old_push_time)
        })
        .collect()
}

fn to_relative(t: Timestamp) -> String {
    let now = Timestamp::now();
    if t > now {
        return String::from("in the future");
    }
    let mut diff = (now - t).as_secs();
    if diff < 90 {
        return ago(diff, "second");
    }
    diff = (diff + 30) / 60;
    if diff < 90 {
        return ago(diff, "minute");
    }
    diff = (diff + 30) / 60;
    if diff < 36 {
        return ago(diff, "hour");
    }
    diff = (diff + 12) / 24;
    if diff < 14 {
        return ago(diff, "day");
    }
    // 10 weeks
    if diff < 70 {
        return ago((diff + 3) / 7, "week");
    }
    // 1 year
    if diff < 365 {
        return ago((diff + 15) / 30, "month");
    }
    // 5 years
    if diff < 365 * 5 {
        // x = 365 / 12
        // result = diff / x
        // for rounding, result = (diff + x / 2) / x
        //                      = (2diff + x) / 2x
        // take in x, result = (2diff + 365 / 12) / (2 * 365 / 12)
        //                   = (2 * 12 * diff + 365) / (2 * 365)
        let total_months = (2 * 12 * diff + 365) / (2 * 365);
        let years = total_months / 12;
        let months = total_months % 12;
        if months != 0 {
            return format!("{}, {}", sp(years, "year"), ago(months, "month"));
        }
        return ago(years, "year");
    }
    // 182 / 365 = 0.49… < 0.5, so the rounding result should be 0 years. (182 + 182) / 365 < 1, which is correct.
    // However, in Git source code, they choose `183` here. (182 + 183) / 365 = 1, which is wrong.
    ago((diff + 182) / 365, "year")
}

#[inline]
fn sp(x: i64, unit: &str) -> String {
    format!("{x} {unit}{}", if x == 1 { "" } else { "s" })
}

#[inline]
fn ago(x: i64, unit: &str) -> String {
    format!("{} ago", sp(x, unit))
}
