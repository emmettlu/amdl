use crate::{config::Config, fairplay, fairplay_mp4, flac, wrapper};
use anyhow::{Context, Result, anyhow, ensure};
use clap::ValueEnum;
use futures_util::{StreamExt, stream};
use m3u8_rs::{ByteRange, MediaPlaylist, parse_master_playlist_res, parse_media_playlist_res};
use ntex::{client::Client, http::header, rt::Arbiter, util::Bytes};
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{BufWriter, Write},
    num::NonZeroUsize,
    ops::Range,
    path::PathBuf,
    time::Duration,
};
use url::Url;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    #[default]
    Alac,
    Aac,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Download {
    pub url: Box<str>,
    #[serde(default)]
    pub codec: Codec,
}

pub enum Source {
    Song(Box<str>),
    Album { storefront: Box<str>, id: Box<str> },
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 20 && id.bytes().all(|c| c.is_ascii_digit())
}

pub fn source(input: &str) -> Result<Source> {
    source_url(&Url::parse(input)?)
}

fn source_url(url: &Url) -> Result<Source> {
    ensure!(
        url.scheme() == "https"
            && url.host_str() == Some("music.apple.com")
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none(),
        "expected an Apple Music URL"
    );
    let mut parts = url.path().trim_matches('/').split('/');
    let storefront = parts.next().context("missing storefront")?;
    ensure!(
        storefront.len() == 2 && storefront.bytes().all(|c| c.is_ascii_alphabetic()),
        "invalid storefront"
    );
    let kind = parts.next().context("expected a song or album link")?;
    let id = parts.next_back().context("missing Apple Music ID")?;
    ensure!(valid_id(id), "invalid Apple Music ID");
    match kind {
        "song" => Ok(Source::Song(id.into())),
        "album" => {
            if let Some((_, track)) = url.query_pairs().find(|(name, _)| name == "i") {
                ensure!(valid_id(&track), "invalid track ID");
                return Ok(Source::Song(track.into()));
            }
            Ok(Source::Album {
                storefront: storefront.to_ascii_lowercase().into_boxed_str(),
                id: id.into(),
            })
        }
        _ => Err(anyhow!("expected a song or album link")),
    }
}

fn album_track_ids(body: &str, page: &Url, storefront: &str, album: &str) -> Result<Vec<Box<str>>> {
    let html = Html::parse_document(body);
    let metadata = Selector::parse(r#"head meta[property][content]"#).expect("valid meta selector");
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    let mut track_count = None;
    for meta in html.select(&metadata) {
        let tag = meta.value();
        let Some(content) = tag.attr("content") else {
            continue;
        };
        match tag.attr("property") {
            Some("music:song_count") => {
                track_count = content.parse::<usize>().ok();
                continue;
            }
            Some("music:song") => {}
            _ => continue,
        }
        let Ok(url) = page.join(content) else {
            continue;
        };
        let mut parts = url.path().trim_matches('/').split('/');
        if parts.next() != Some(storefront) {
            continue;
        }
        match parts.next() {
            Some("song") => {}
            Some("album") if parts.next_back() == Some(album) => {}
            _ => continue,
        }
        if let Ok(Source::Song(id)) = source_url(&url)
            && seen.insert(id.clone())
        {
            ids.push(id);
        }
    }
    ensure!(
        !ids.is_empty(),
        "no songs found in Apple Music album {album} ({storefront})"
    );
    if let Some(expected) = track_count {
        ensure!(
            ids.len() == expected,
            "Apple Music album {album} listed {} of {expected} tracks",
            ids.len()
        );
    }
    Ok(ids)
}

async fn album_tracks(client: &Client, storefront: &str, id: &str) -> Result<Vec<Box<str>>> {
    let mut url = Url::parse(&format!("https://music.apple.com/{storefront}/album/{id}"))?;
    for _ in 0..=3 {
        let response = client
            .get(url.as_str())
            .header(header::ACCEPT, "text/html")
            .header(header::USER_AGENT, "amdl/0.1")
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| anyhow!("{e}"))
            .context("fetch Apple Music album")?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(header::LOCATION)
                .context("Apple Music album redirect has no location")?;
            url = url.join(location.to_str()?)?;
            ensure!(
                matches!(source_url(&url)?, Source::Album { storefront: region, id: album }
                    if region.as_ref() == storefront && album.as_ref() == id),
                "Apple Music redirected to a different album or storefront"
            );
            continue;
        }
        ensure!(
            response.status().is_success(),
            "Apple Music album HTTP {}",
            response.status()
        );
        let body = response
            .body()
            .limit(16 << 20)
            .timeout(Duration::from_secs(15))
            .await
            .map_err(|e| anyhow!("{e}"))
            .context("read Apple Music album")?;
        return album_track_ids(std::str::from_utf8(&body)?, &url, storefront, id);
    }
    Err(anyhow!("too many Apple Music album redirects"))
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum Output {
    Song { path: PathBuf },
    Album { paths: Vec<PathBuf> },
}

pub async fn run(
    config: &Config,
    worker: &Arbiter,
    source: Source,
    codec: Codec,
) -> Result<Output> {
    let client = Client::new();
    match source {
        Source::Song(id) => {
            let staged = fetch_track(config, &client, &id, codec).await?;
            let path = finish_track(config, &client, worker, &id, staged).await?;
            Ok(Output::Song { path })
        }
        Source::Album { storefront, id } => {
            let tracks = album_tracks(&client, &storefront, &id).await?;
            let mut config = config.clone();
            config.downloads_dir.push(id.as_ref());
            let paths: Vec<_> = tracks
                .iter()
                .map(|track| output_path(&config, track, codec))
                .collect();
            let mut pending = tracks
                .iter()
                .zip(&paths)
                .enumerate()
                .filter(|(_, (_, path))| !path.is_file())
                .map(|(index, (track, _))| (index, track.as_ref()));
            let track_context = |(index, track): (usize, &str)| {
                format!("album {id}, track {}/{} ({track})", index + 1, tracks.len())
            };
            let fetch = async |job: (usize, &str)| {
                fetch_track(&config, &client, job.1, codec)
                    .await
                    .with_context(|| track_context(job))
            };
            let finish = async |job: (usize, &str), staged| {
                finish_track(&config, &client, worker, job.1, staged)
                    .await
                    .with_context(|| track_context(job))
            };
            if let Some(mut job) = pending.next() {
                let mut staged = fetch(job).await?;
                for next in pending {
                    // A failed download must still let the preceding track finish.
                    let (_, fetched) = futures_lite::future::try_zip(finish(job, staged), async {
                        Ok(fetch(next).await)
                    })
                    .await?;
                    staged = fetched?;
                    job = next;
                }
                finish(job, staged).await?;
            }
            Ok(Output::Album { paths })
        }
    }
}

fn output_path(config: &Config, id: &str, codec: Codec) -> PathBuf {
    let ext = if matches!(codec, Codec::Alac) && config.to_flac {
        "flac"
    } else {
        "m4a"
    };
    let codec_name = match codec {
        Codec::Alac => "alac",
        Codec::Aac => "aac",
    };
    config
        .downloads_dir
        .join(format!("{id}-{codec_name}.{ext}"))
}

async fn playlist(client: &Client, url: &Url) -> Result<Bytes> {
    let response = client
        .get(url.as_str())
        .send()
        .await
        .map_err(|e| anyhow!("{e}"))?;
    ensure!(
        response.status().is_success(),
        "playlist HTTP {}",
        response.status()
    );
    response
        .body()
        .limit(8 << 20)
        .await
        .map_err(|e| anyhow!("{e}"))
}

fn media_url(base: &Url, relative: &str) -> Result<Url> {
    let url = base.join(relative)?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none(),
        "invalid media URL"
    );
    Ok(url)
}

struct MediaPart {
    url: Url,
    range: Option<Range<u64>>,
}

impl MediaPart {
    fn new(url: Url, range: Option<&ByteRange>, previous: Option<&Self>) -> Result<Self> {
        let range = if let Some(range) = range {
            let start = range
                .offset
                .or_else(|| {
                    previous
                        .filter(|part| part.url == url)
                        .and_then(|part| part.range.as_ref())
                        .map(|range| range.end)
                })
                .context("missing byte range offset")?;
            let end = start
                .checked_add(range.length)
                .context("byte range overflow")?;
            ensure!(end > start, "empty byte range");
            Some(start..end)
        } else {
            None
        };
        Ok(Self { url, range })
    }

    async fn download(self, client: &Client) -> Result<Vec<Bytes>> {
        let mut request = client.get(self.url.as_str());
        if let Some(range) = &self.range {
            request = request.header(
                header::RANGE,
                format!("bytes={}-{}", range.start, range.end - 1),
            );
        }
        let response = request.send().await.map_err(|e| anyhow!("{e}"))?;
        if let Some(range) = &self.range {
            ensure!(
                response.status().as_u16() == 206,
                "media server ignored range"
            );
            let prefix = format!("bytes {}-{}/", range.start, range.end - 1);
            ensure!(
                response
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .and_then(|s| s.to_str().ok())
                    .is_some_and(|s| s.starts_with(&prefix)),
                "incorrect Content-Range"
            );
        } else {
            ensure!(
                response.status().as_u16() == 200,
                "media HTTP {}",
                response.status()
            );
        }
        let expected = self.range.map(|range| range.end - range.start);
        let mut payload = response.take_payload();
        let mut bytes = 0u64;
        let mut chunks = Vec::new();
        while let Some(chunk) = payload.next().await {
            let chunk = chunk.map_err(|e| anyhow!("{e}"))?;
            bytes += chunk.len() as u64;
            ensure!(
                expected.is_none_or(|size| bytes <= size),
                "media segment exceeds byte range"
            );
            chunks.push(chunk);
        }
        ensure!(
            bytes > 0 && expected.is_none_or(|size| bytes == size),
            "incomplete media segment"
        );
        Ok(chunks)
    }
}

async fn download_media(
    client: &Client,
    media: &Url,
    list: &MediaPlaylist,
    file: &mut impl Write,
    concurrency: NonZeroUsize,
) -> Result<()> {
    let mut parts = Vec::with_capacity(list.segments.len() + 1);
    let mut init = None;
    for segment in &list.segments {
        if let Some(map) = &segment.map {
            if init.is_none() {
                let range = map.byte_range.as_ref().map(|range| ByteRange {
                    length: range.length,
                    offset: Some(range.offset.unwrap_or(0)),
                });
                parts.push(MediaPart::new(
                    media_url(media, &map.uri)?,
                    range.as_ref(),
                    parts.last(),
                )?);
                init = Some(map);
            } else {
                ensure!(init == Some(map), "multiple MP4 initialization sections");
            }
        }
        parts.push(MediaPart::new(
            media_url(media, &segment.uri)?,
            segment.byte_range.as_ref(),
            parts.last(),
        )?);
    }
    let mut pending = stream::iter(parts)
        .map(|part| part.download(client))
        .buffered(concurrency.get());
    while let Some(result) = pending.next().await {
        for chunk in result? {
            file.write_all(&chunk)?;
        }
    }
    Ok(())
}

fn fairplay_keys(body: &[u8]) -> Result<Vec<&str>> {
    let text = std::str::from_utf8(body).context("invalid HLS playlist encoding")?;
    let mut uris = vec![fairplay::PREFETCH_URI];
    let mut encrypted = false;
    let mut fairplay = false;
    for line in text.lines().map(str::trim) {
        let Some(attributes) = line.strip_prefix("#EXT-X-KEY:") else {
            continue;
        };
        let mut method = None;
        let mut uri = None;
        let mut format = None;
        // Quoted attributes may contain commas, including Widevine data URIs.
        let mut quoted = false;
        for attribute in attributes.split(|ch| {
            if ch == '"' {
                quoted = !quoted;
            }
            ch == ',' && !quoted
        }) {
            let Some((name, value)) = attribute.trim().split_once('=') else {
                continue;
            };
            let value = value.trim().trim_matches('"');
            match name {
                "METHOD" => method = Some(value),
                "URI" => uri = Some(value),
                "KEYFORMAT" => format = Some(value),
                _ => {}
            }
        }
        if method == Some("NONE") {
            continue;
        }
        encrypted = true;
        if method.is_none_or(|method| method == "SAMPLE-AES")
            && format.is_none_or(|f| f == "com.apple.streamingkeydelivery")
            && let Some(uri) = uri.filter(|uri| uri.starts_with("skd://"))
        {
            fairplay = true;
            if !uris.contains(&uri) {
                uris.push(uri);
            }
        }
    }
    ensure!(!encrypted || fairplay, "unsupported HLS encryption");
    if !encrypted {
        uris.clear();
    }
    Ok(uris)
}

struct StagedTrack {
    file: tempfile::NamedTempFile,
    dest: PathBuf,
    key_uris: Vec<Box<str>>,
    convert: bool,
}

async fn fetch_track(
    config: &Config,
    client: &Client,
    id: &str,
    codec: Codec,
) -> Result<StagedTrack> {
    let manifest = wrapper::manifest(config, client, id).await?;
    let master_url = media_url(&manifest, manifest.as_str())?;
    let master = parse_master_playlist_res(&playlist(client, &master_url).await?)
        .map_err(|_| anyhow!("invalid master playlist"))?;
    let variant = master
        .variants
        .iter()
        .filter(|v| {
            let mut codecs = v
                .codecs
                .as_deref()
                .unwrap_or_default()
                .split(',')
                .map(str::trim);
            match codec {
                Codec::Alac => codecs.any(|c| c == "alac"),
                Codec::Aac => codecs.any(|c| c == "mp4a.40.2"),
            }
        })
        .max_by_key(|v| v.bandwidth)
        .context("requested codec unavailable")?;
    let media = media_url(&master_url, &variant.uri)?;
    let media_body = playlist(client, &media).await?;
    let key_uris = fairplay_keys(&media_body)?
        .into_iter()
        .map(Box::from)
        .collect();
    let list =
        parse_media_playlist_res(&media_body).map_err(|_| anyhow!("invalid media playlist"))?;
    ensure!(
        list.end_list && !list.segments.is_empty(),
        "expected a complete track playlist"
    );
    ensure!(
        list.segments[0].map.is_some(),
        "expected fragmented MP4 audio"
    );
    let convert = matches!(codec, Codec::Alac) && config.to_flac;
    fs::create_dir_all(&config.downloads_dir)?;
    let dest = output_path(config, id, codec);
    ensure!(!dest.exists(), "output already exists: {}", dest.display());
    let mut staged = tempfile::NamedTempFile::new_in(&config.downloads_dir)?;
    let mut file = BufWriter::with_capacity(64 * 1024, staged.as_file_mut());
    download_media(
        client,
        &media,
        &list,
        &mut file,
        config.download_concurrency,
    )
    .await?;
    file.flush()?;
    drop(file);
    Ok(StagedTrack {
        file: staged,
        dest,
        key_uris,
        convert,
    })
}

async fn finish_track(
    config: &Config,
    client: &Client,
    worker: &Arbiter,
    id: &str,
    StagedTrack {
        mut file,
        dest,
        key_uris,
        convert,
    }: StagedTrack,
) -> Result<PathBuf> {
    let mut keys = HashMap::new();
    let plan = if key_uris.is_empty() {
        None
    } else {
        let (returned, plan) = worker
            .handle()
            .spawn(async move {
                let plan =
                    fairplay_mp4::Plan::read(file.as_file_mut()).context("parse encrypted MP4")?;
                Ok::<_, anyhow::Error>((file, plan))
            })
            .await
            .context("media worker stopped")??;
        file = returned;
        for description in plan.descriptions() {
            let uri = key_uris
                .get((description - 1) as usize)
                .context("missing FairPlay URI for MP4 sample description")?;
            keys.insert(description, wrapper::key(config, client, id, uri).await?);
        }
        Some(plan)
    };
    let encode = convert.then(|| (config.ffmpeg.clone(), config.flac_compression_level));
    worker
        .handle()
        .spawn(async move {
            if let Some(plan) = plan {
                plan.decrypt(file.as_file_mut(), &keys)
                    .context("decrypt FairPlay audio samples")?;
            }
            if let Some((ffmpeg, level)) = encode {
                flac::encode(&ffmpeg, level, file.path(), &dest)?;
            } else {
                file.as_file().sync_all()?;
                file.persist_noclobber(&dest)?;
            }
            Ok(dest)
        })
        .await
        .context("media worker stopped")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[ntex::test]
    async fn downloads_hls_parts_concurrently_in_playlist_order() -> Result<()> {
        use ntex::{
            time::{sleep, timeout},
            web::{self, App, HttpRequest, HttpResponse, test},
        };
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let first_segment_requested = Arc::new(AtomicBool::new(false));
        let server = test::server(async move |_| {
            let first_segment_requested = first_segment_requested.clone();
            App::new().service(
                web::resource("/{file}").to(async move |request: HttpRequest| {
                    let range = request.headers().get(header::RANGE).map(|v| v.as_bytes());
                    let (content_range, bytes) = match (request.path(), range) {
                        ("/media.mp4", Some(b"bytes=0-1")) => {
                            while !first_segment_requested.load(Ordering::Relaxed) {
                                sleep(Duration::from_millis(10)).await;
                            }
                            ("bytes 0-1/7", "in")
                        }
                        ("/media.mp4", Some(b"bytes=2-4")) => {
                            first_segment_requested.store(true, Ordering::Relaxed);
                            ("bytes 2-4/7", "its")
                        }
                        ("/media.mp4", Some(b"bytes=5-6")) => ("bytes 5-6/7", "eg"),
                        ("/tail.mp4", None) => return HttpResponse::Ok().body("tail"),
                        _ => return HttpResponse::BadRequest().build(),
                    };
                    HttpResponse::PartialContent()
                        .header(header::CONTENT_RANGE, content_range)
                        .body(bytes)
                }),
            )
        });
        let list = parse_media_playlist_res(
            br#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:1
#EXT-X-MAP:URI="media.mp4",BYTERANGE="2"
#EXTINF:1,
#EXT-X-BYTERANGE:3
media.mp4
#EXTINF:1,
#EXT-X-BYTERANGE:2
media.mp4
#EXTINF:1,
tail.mp4
#EXT-X-ENDLIST
"#,
        )
        .map_err(|_| anyhow!("invalid test playlist"))?;
        let mut output = Vec::new();
        timeout(
            Duration::from_secs(5),
            download_media(
                &Client::new(),
                &Url::parse(&server.url("/playlist.m3u8"))?,
                &list,
                &mut output,
                NonZeroUsize::new(2).unwrap(),
            ),
        )
        .await
        .map_err(|_| anyhow!("HLS parts did not download concurrently"))??;
        assert_eq!(output, b"initsegtail");
        Ok(())
    }

    #[test]
    fn fairplay_keys_keep_description_order_across_other_formats() {
        let playlist = br#"
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="skd://itunes.apple.com/P000000000/s1/e1"
#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI="data:text/plain;base64,AAAA",KEYFORMAT="widevine"
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="skd://song/key"
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="skd://song/key"
"#;
        assert_eq!(
            fairplay_keys(playlist).unwrap(),
            [fairplay::PREFETCH_URI, "skd://song/key"]
        );
        assert!(fairplay_keys(br#"#EXT-X-KEY:METHOD=AES-128,URI="key""#).is_err());
        assert!(fairplay_keys(b"#EXT-X-KEY:METHOD=NONE").unwrap().is_empty());
    }

    #[test]
    fn album_share_links_use_the_track_id() {
        assert!(matches!(
            source("https://music.apple.com/us/album/title/12?i=34").unwrap(),
            Source::Song(id) if id.as_ref() == "34"
        ));
        assert!(matches!(
            source("https://music.apple.com/us/song/title/56").unwrap(),
            Source::Song(id) if id.as_ref() == "56"
        ));
        assert!(matches!(
            source("https://music.apple.com/cn/album/title/12").unwrap(),
            Source::Album { storefront, id } if storefront.as_ref() == "cn" && id.as_ref() == "12"
        ));
        assert!(source("https://example.org/us/song/title/12").is_err());
    }

    #[test]
    fn album_tracks_preserve_order_and_exclude_unrelated_links() {
        let page = Url::parse("https://music.apple.com/cn/album/12").unwrap();
        let html = r#"
            <head>
                <meta property="music:song_count" content="2">
                <meta property="music:song" content="/cn/song/56">
                <meta property="music:song" content="/cn/album/12?i=34&amp;l=en">
                <meta property="music:song" content="/cn/song/56">
                <meta property="music:song" content="/cn/album/99?i=8">
                <meta property="music:song" content="https://example.org/cn/song/9">
            </head>
            <body><a href="/cn/song/7">Recommendation</a></body>
        "#;
        assert_eq!(
            album_track_ids(html, &page, "cn", "12").unwrap(),
            [Box::<str>::from("56"), Box::from("34")]
        );
        assert!(album_track_ids("", &page, "cn", "12").is_err());
        assert!(
            album_track_ids(
                &html.replace("content=\"2\"", "content=\"3\""),
                &page,
                "cn",
                "12"
            )
            .is_err()
        );
    }
}
