use std::path::Path;

use anstream::println;

use crate::docker_client::DockerClient;
use crate::{output, theme::format_id};

pub async fn run_ps(speck_home: &Path) -> anyhow::Result<()> {
    let sock_path = speck_home.join("speck.sock");
    let client = DockerClient::new(&sock_path);

    let resp = client.get("/containers/json?all=true").await?;
    let containers = resp
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("unexpected response format from /containers/json"))?;

    if containers.is_empty() {
        println!("No containers");
        return Ok(());
    }

    let rows: Vec<[String; 4]> = containers
        .iter()
        .map(|c| {
            [
                format_id(c["Id"].as_str().unwrap_or("")),
                c["Image"].as_str().unwrap_or("").to_owned(),
                c["State"].as_str().unwrap_or("").to_owned(),
                c["Created"].as_str().unwrap_or("").to_owned(),
            ]
        })
        .collect();
    anstream::print!(
        "{}",
        output::table(
            &["CONTAINER ID", "IMAGE", "STATUS", "CREATED"],
            &rows,
            2,
            "  ",
            crate::theme::stdout_color(),
        )
    );

    Ok(())
}
