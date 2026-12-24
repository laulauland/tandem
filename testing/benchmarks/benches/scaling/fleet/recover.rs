use jj_tandem_protocol::forge::{LogResponse, TreeListResponse};

use super::*;

pub(super) fn check(host: &mut Host, cfg: Config, agents: &[Agent]) -> Result<Value> {
    let disk = host.root.path().join("disk");
    fs::remove_dir_all(&disk)?;
    isolated_home(&disk)?;
    let mut server = host.server();
    server.start_again()?;
    let ready = server.wait_until_ready(&host.http, &host.origin)?;
    drop(server);
    eprintln!(
        "   the new server was ready after {:.1} s",
        ready.as_secs_f64()
    );
    let started = Instant::now();

    for repo in 0..cfg.repos {
        let url = format!("{}/repos/fleet-{repo}/api", host.origin);
        let history = land_history(&host.http, &url)?;
        let main = tree(&host.http, &url, "main")?;
        for agent in agents.iter().filter(|a| a.edit.agent % cfg.repos == repo) {
            let last = agent.edit;
            let name = format!("agent-{}", last.agent);
            let workspace = tree(&host.http, &url, &format!("workspace:{name}"))
                .with_context(|| format!("recover {}", last.name()))?;
            for (edit, commit) in &agent.lands {
                ensure!(
                    history.get(&edit.name()) == Some(commit),
                    "lost or wrong land {}",
                    edit.name()
                );
            }
            // Each land carries all earlier edits from this workspace too.
            let landed = agent.lands.last().map_or(0, |(edit, _)| edit.round);
            for round in 1..=last.round {
                let edit = Edit { round, ..last };
                verify(&host.http, &url, &workspace, edit).context("save")?;
                if round <= landed {
                    verify(&host.http, &url, &main, edit).context("land")?;
                }
            }
        }
    }
    eprintln!("   cold recovery passed (seed {})", cfg.seed);
    Ok(json!({ "ready_s": ready.as_secs_f64(), "check_s": started.elapsed().as_secs_f64() }))
}

fn land_history(http: &Client, url: &str) -> Result<BTreeMap<String, String>> {
    let mut history = BTreeMap::new();
    let mut tip = "main".to_string();
    loop {
        let page: LogResponse = http
            .get(format!("{url}/log?limit=500&revset=::{tip}"))
            .send()?
            .error_for_status()?
            .json()?;
        for commit in &page.commits {
            let name = commit.description.trim();
            ensure!(
                history
                    .insert(name.to_owned(), commit.commit_id.clone())
                    .is_none(),
                "duplicated land {name}"
            );
        }
        if page.commits.len() < 500 {
            return Ok(history);
        }
        let Some(parent) = page.commits.last().and_then(|c| c.parents.first()) else {
            return Ok(history);
        };
        tip.clone_from(parent);
    }
}

type Tree = BTreeMap<String, Vec<String>>;

fn tree(http: &Client, url: &str, rev: &str) -> Result<Tree> {
    let listing: TreeListResponse = http
        .get(format!("{url}/tree?rev={rev}"))
        .send()?
        .error_for_status()?
        .json()?;
    let mut tree = Tree::new();
    for entry in listing.entries {
        if let Some(id) = entry.id {
            tree.entry(entry.path).or_default().push(id);
        }
    }
    Ok(tree)
}

fn verify(http: &Client, url: &str, tree: &Tree, edit: Edit) -> Result<()> {
    for f in edit.files() {
        let mut contents = Vec::new();
        for id in tree.get(&edit.path(f)).into_iter().flatten() {
            contents.push(
                http.get(format!("{url}/objects/file/{id}"))
                    .send()?
                    .error_for_status()
                    .with_context(|| edit.name())?
                    .bytes()?,
            );
        }
        let bytes: Vec<&[u8]> = contents.iter().map(AsRef::as_ref).collect();
        edit.check(f, &bytes).map_err(anyhow::Error::msg)?;
    }
    Ok(())
}
