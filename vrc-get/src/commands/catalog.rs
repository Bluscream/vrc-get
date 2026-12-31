/*
 * Copyright (c) 2023 anatawa12 and other contributors
 * SPDX-License-Identifier: MPL-2.0
 *
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org.
 */

use super::ResultExt;
use clap::{Parser, Subcommand};
use indexmap::IndexMap;
use reqwest::Url;
use vrc_get_vpm::environment::{AddRepositoryErr, Settings, add_remote_repo};
use vrc_get_vpm::io::DefaultEnvironmentIo;

// Keep in sync with vrc-get-gui/lib/catalog.ts
const CATALOG_URLS: [&str; 2] = [
    "https://raw.githubusercontent.com/kurotu/vpm-catalog/master/repositories.txt",
    "https://raw.githubusercontent.com/vrc-get/vrc-get/master/repositories.alcomrepositories",
];

/// List or add remote VPM package catalog repositories from global catalog feeds
#[derive(Subcommand)]
pub enum Catalog {
    List(List),
    #[command(visible_alias = "install")]
    Add(Add),
}

multi_command!(Catalog is List, Add);

/// List all available catalog repositories
#[derive(Parser)]
#[command(author, version)]
pub struct List {}

impl List {
    pub async fn run(self) {
        let repositories = fetch_catalog(&online_client()).await;
        println!("Found {} catalog repositories:", repositories.len());
        for url in repositories {
            println!("- {url}");
        }
    }
}

/// Add / install a catalog repository into user environment by URL or search query
#[derive(Parser)]
#[command(author, version)]
pub struct Add {
    /// URL or name search query for the repository feed
    #[arg()]
    query: String,
}

impl Add {
    pub async fn run(self) {
        let client = online_client();
        let io = DefaultEnvironmentIo::new_default();
        let mut settings = Settings::load(&io).await.exit_context("loading settings");

        let url = if self.query.starts_with("http://") || self.query.starts_with("https://") {
            self.query
        } else {
            let query = self.query.to_lowercase();
            let mut matches = fetch_catalog(&client).await;
            matches.retain(|url| url.to_lowercase().contains(&query));
            match <[String; 1]>::try_from(matches) {
                Ok([url]) => url,
                Err(matches) if matches.is_empty() => {
                    exit_with!("no catalog repository matching '{}' found", self.query)
                }
                Err(matches) => exit_with!(
                    "{} catalog repositories match '{}'. specify one of them:\n- {}",
                    matches.len(),
                    self.query,
                    matches.join("\n- ")
                ),
            }
        };
        let url = Url::parse(&url).exit_context("parsing the repository url");
        if url.scheme() != "https" {
            exit_with!("only https repositories can be added from the catalog: {url}");
        }

        println!("Adding repository feed from {url}...");
        match add_remote_repo(
            &mut settings,
            url.clone(),
            None,
            IndexMap::new(),
            &io,
            &client,
        )
        .await
        {
            Ok(()) => {
                settings.save(&io).await.exit_context("saving settings");
                println!("Successfully added repository feed: {url}");
            }
            Err(AddRepositoryErr::AlreadyAdded) => println!("Repository is already added: {url}"),
            Err(e) => exit_with!("error adding repository: {e}"),
        }
    }
}

fn online_client() -> reqwest::Client {
    crate::create_client(false).unwrap_or_else(|| exit_with!("offline mode"))
}

/// Fetches the catalog feeds. A feed that is not available is skipped with a warning.
async fn fetch_catalog(client: &reqwest::Client) -> Vec<String> {
    async fn fetch(client: &reqwest::Client, url: &str) -> reqwest::Result<String> {
        let response = client.get(url).send().await?;
        response.error_for_status()?.text().await
    }

    let mut feeds = Vec::new();
    for url in CATALOG_URLS {
        match fetch(client, url).await {
            Ok(feed) => feeds.push(feed),
            Err(e) => eprintln!("warning: cannot fetch the catalog feed: {e}"),
        }
    }
    if feeds.is_empty() {
        exit_with!("no catalog feed is available");
    }
    merge_feeds(&feeds)
}

/// Lists the urls in the feeds, one per line with `#` comments, without duplicates.
fn merge_feeds(feeds: &[String]) -> Vec<String> {
    let mut urls = Vec::<String>::new();
    for line in feeds.iter().flat_map(|feed| feed.lines()).map(str::trim) {
        if !line.is_empty()
            && !line.starts_with('#')
            && !urls.iter().any(|url| url.eq_ignore_ascii_case(line))
        {
            urls.push(line.to_string());
        }
    }
    urls
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_feeds_without_comments_and_duplicates() {
        let feeds = [
            "# comment\nhttps://a.example/index.json\r\n\nhttps://B.example/vpm.json\n".to_string(),
            "https://b.example/vpm.json\n  https://c.example/  \n#https://disabled.example/"
                .to_string(),
        ];
        assert_eq!(
            merge_feeds(&feeds),
            [
                "https://a.example/index.json",
                "https://B.example/vpm.json",
                "https://c.example/"
            ]
        );
    }
}
