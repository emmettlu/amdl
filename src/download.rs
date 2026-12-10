use crate::{config::Config, fairplay, fairplay_mp4, flac, upload, wrapper};
use anyhow::{Context, Result, anyhow, ensure};
use futures_util::{StreamExt, future::try_join, stream};
use indexmap::IndexSet;
use m3u8_rs::{
    AlternativeMediaType, ByteRange, MasterPlaylist, MediaPlaylist, parse_master_playlist_res,
    parse_media_playlist_res,
};
use ntex::{
    channel::mpsc,
    client::{Client, ClientResponse},
    http::header,
    rt::spawn_blocking,
    time::timeout,
    util::{Bytes, BytesMut, Counter},
};
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Seek, SeekFrom, Write},
    num::{NonZeroU64, NonZeroUsize},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use tempfile::NamedTempFile;
use url::Url;

const IO_BUFFER: usize = 64 << 10;
const MEDIA_IDLE: Duration = Duration::from_secs(30);
const MAX_MERGED_RANGE: u64 = 4 << 20;

static FLAC_ENCODER: Mutex<()> = Mutex::new(());

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Download {
    pub url: Box<str>,
    pub prefer_quality: Option<bool>,
}

pub struct Source {
    storefront: [u8; 2],
    id: Box<str>,
    kind: SourceKind,
}

enum SourceKind {
    Song(Option<Box<str>>),
    Album,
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
    let storefront: [u8; 2] = parts
        .next()
        .context("missing storefront")?
        .as_bytes()
        .try_into()
        .ok()
        .filter(|value: &[u8; 2]| value.iter().all(u8::is_ascii_alphabetic))
        .context("invalid storefront")?
        .map(|byte| byte.to_ascii_lowercase());
    let kind = parts.next().context("expected a song or album link")?;
    let id = parts.next_back().context("missing Apple Music ID")?;
    ensure!(valid_id(id), "invalid Apple Music ID");
    let (id, kind) = match kind {
        "song" => (id.into(), SourceKind::Song(None)),
        "album" => {
            if let Some((_, track)) = url.query_pairs().find(|(name, _)| name == "i") {
                ensure!(valid_id(&track), "invalid track ID");
                (track.into(), SourceKind::Song(Some(id.into())))
            } else {
                (id.into(), SourceKind::Album)
            }
        }
        _ => return Err(anyhow!("expected a song or album link")),
    };
    Ok(Source {
        storefront,
        id,
        kind,
    })
}

fn metadata(html: &Html) -> impl Iterator<Item = (&str, &str)> {
    static METADATA: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse("head meta[property][content]").unwrap());
    html.select(&METADATA).filter_map(|element| {
        let tag = element.value();
        Some((tag.attr("property")?, tag.attr("content")?))
    })
}

fn album_track_ids(
    html: &Html,
    page: &Url,
    storefront: [u8; 2],
    album: &str,
) -> Result<Vec<Box<str>>> {
    let mut ids = IndexSet::new();
    let mut track_count = None;
    for (property, content) in metadata(html) {
        match property {
            "music:song_count" => {
                track_count = content.parse::<usize>().ok();
                continue;
            }
            "music:song" => {}
            _ => continue,
        }
        if let Some(id) = album_track_id(page, content, storefront, album) {
            ids.insert(id);
        }
    }
    ensure!(
        !ids.is_empty(),
        "no songs found in Apple Music album {album}"
    );
    if let Some(expected) = track_count {
        ensure!(
            ids.len() == expected,
            "Apple Music album {album} listed {} of {expected} tracks",
            ids.len()
        );
    }
    Ok(ids.into_iter().collect())
}

fn album_track_id(page: &Url, link: &str, storefront: [u8; 2], album: &str) -> Option<Box<str>> {
    let source = source_url(&page.join(link).ok()?).ok()?;
    match source.kind {
        SourceKind::Song(parent)
            if source.storefront == storefront
                && parent.as_deref().is_none_or(|id| id == album) =>
        {
            Some(source.id)
        }
        _ => None,
    }
}

async fn catalog_page(
    client: &Client,
    storefront: [u8; 2],
    kind: &str,
    id: &str,
) -> Result<(Url, Html)> {
    let region = std::str::from_utf8(&storefront)?;
    let mut url = Url::parse(&format!("https://music.apple.com/{region}/{kind}/{id}"))?;
    for _ in 0..=3 {
        let response = client
            .get(url.as_str())
            .header(header::ACCEPT, "text/html")
            .header(header::USER_AGENT, "amdl/0.1")
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| anyhow!("{e}"))
            .context("fetch Apple Music catalog page")?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(header::LOCATION)
                .context("Apple Music redirect has no location")?;
            url = url.join(location.to_str()?)?;
            let source = source_url(&url)?;
            ensure!(
                source.storefront == storefront
                    && source.id.as_ref() == id
                    && matches!(
                        (kind, source.kind),
                        ("album", SourceKind::Album) | ("song", SourceKind::Song(_))
                    ),
                "Apple Music redirected to a different catalog item"
            );
            continue;
        }
        ensure!(
            response.status().is_success(),
            "Apple Music catalog HTTP {}",
            response.status()
        );
        let body = response
            .body()
            .limit(16 << 20)
            .timeout(Duration::from_secs(15))
            .await
            .map_err(|e| anyhow!("{e}"))
            .context("read Apple Music catalog page")?;
        return Ok((url, Html::parse_document(std::str::from_utf8(&body)?)));
    }
    Err(anyhow!("too many Apple Music catalog redirects"))
}

#[derive(Deserialize)]
#[serde(tag = "@type")]
enum CatalogMetadata {
    MusicAlbum {
        name: Box<str>,
        #[serde(rename = "byArtist", default)]
        artists: Vec<Artist>,
        #[serde(default)]
        tracks: Vec<CatalogTrack>,
    },
    #[serde(alias = "MusicRecording")]
    MusicComposition { name: Box<str> },
}

#[derive(Deserialize)]
struct Artist {
    name: Box<str>,
}

#[derive(Deserialize)]
struct CatalogTrack {
    name: Box<str>,
    url: Box<str>,
}

fn catalog_metadata(html: &Html) -> impl Iterator<Item = CatalogMetadata> {
    static JSON_LD: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse("head script[type='application/ld+json']").unwrap());
    html.select(&JSON_LD)
        .filter_map(|node| sonic_rs::from_str(node.text().next()?).ok())
}

fn safe_name(value: &str, limit: usize) -> String {
    let mut name = String::new();
    for ch in value.trim().chars() {
        let ch = if ch.is_control() || "/\\:*?\"<>|".contains(ch) {
            '_'
        } else {
            ch
        };
        if name.len() + ch.len_utf8() > limit {
            break;
        }
        name.push(ch);
    }
    let mut name = name.trim_matches([' ', '.']).to_owned();
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| matches!(n.as_bytes(), [b'1'..=b'9']) || matches!(n, "¹" | "²" | "³"))
    {
        name.insert(0, '_');
    }
    name
}

struct Album {
    folder: String,
    tracks: Vec<(Box<str>, String)>,
}

fn album_details(html: &Html, page: &Url, storefront: [u8; 2], id: &str) -> Result<Album> {
    static SUBTITLE: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse("[data-testid='product-subtitles']").unwrap());
    let ids = album_track_ids(html, page, storefront, id)?;
    let mut folder = id.to_owned();
    let mut names = HashMap::new();
    if let Some(CatalogMetadata::MusicAlbum {
        name,
        artists,
        tracks,
    }) = catalog_metadata(html).find(|entry| matches!(entry, CatalogMetadata::MusicAlbum { .. }))
    {
        let mut artist = artists
            .iter()
            .map(|artist| artist.name.as_ref())
            .filter(|name| !name.trim().is_empty())
            .collect::<Vec<_>>()
            .join(" & ");
        if artist.is_empty()
            && let Some(subtitle) = html.select(&SUBTITLE).next()
        {
            artist = subtitle.text().collect();
        }
        let artist = safe_name(&artist, 110);
        let name = safe_name(&name, 110);
        if !artist.is_empty() && !name.is_empty() {
            folder = format!("{artist}-{name}");
        }
        for track in tracks {
            if let Some(track_id) = album_track_id(page, &track.url, storefront, id) {
                names.insert(track_id, safe_name(&track.name, 180));
            }
        }
    }
    let mut used = HashSet::new();
    let tracks = ids
        .into_iter()
        .map(|id| {
            let mut title = names
                .remove(&id)
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| id.to_string());
            if !used.insert(title.to_lowercase()) {
                title.push('-');
                title.push_str(&id);
                while !used.insert(title.to_lowercase()) {
                    title.push('_');
                }
            }
            (id, title)
        })
        .collect();
    Ok(Album { folder, tracks })
}

async fn album(client: &Client, storefront: [u8; 2], id: &str) -> Result<Album> {
    let (page, html) = catalog_page(client, storefront, "album", id).await?;
    album_details(&html, &page, storefront, id)
}

async fn song_names(
    client: &Client,
    storefront: [u8; 2],
    id: &str,
    mut album_id: Option<Box<str>>,
) -> (String, String) {
    let mut title = id.to_owned();
    if album_id.is_none()
        && let Ok((page, html)) = catalog_page(client, storefront, "song", id).await
    {
        album_id = metadata(&html)
            .find(|(property, _)| *property == "music:album")
            .and_then(|(_, url)| page.join(url).ok())
            .and_then(|url| {
                let source = source_url(&url).ok()?;
                if source.storefront != storefront {
                    return None;
                }
                match source.kind {
                    SourceKind::Song(album) if source.id.as_ref() == id => album,
                    SourceKind::Album => Some(source.id),
                    _ => None,
                }
            });
        if let Some(name) = catalog_metadata(&html)
            .find_map(|entry| match entry {
                CatalogMetadata::MusicComposition { name } => Some(safe_name(&name, 180)),
                _ => None,
            })
            .filter(|name| !name.is_empty())
        {
            title = name;
        }
    }
    if let Some(album_id) = album_id {
        if let Ok(album) = album(client, storefront, &album_id).await {
            if let Some((_, name)) = album
                .tracks
                .into_iter()
                .find(|(track, _)| track.as_ref() == id)
            {
                title = name;
            }
            return (album.folder, title);
        }
        return (album_id.into_string(), title);
    }
    (id.to_owned(), title)
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum Output {
    Song { path: PathBuf },
    Album { paths: Vec<PathBuf> },
}

pub async fn run(
    config: &Config,
    client: &Client,
    base: &Url,
    source: Source,
    prefer_quality: Option<bool>,
) -> Result<Output> {
    let prefer_quality = prefer_quality.unwrap_or(config.prefer_quality);
    let Source {
        storefront,
        id,
        kind,
    } = source;
    match kind {
        SourceKind::Song(album) => {
            let (folder, title) = song_names(client, storefront, &id, album).await;
            let folder = config.downloads_dir.join(folder);
            create_output_dir(folder.clone()).await?;
            let staged = fetch_track(
                config,
                client,
                base,
                (&id, &title),
                prefer_quality,
                &folder,
                false,
            )
            .await?;
            let path = finish_track(config, client, base, &id, staged).await?;
            if config.upload_to_netease {
                upload::enqueue(config, &path).await;
            }
            Ok(Output::Song { path })
        }
        SourceKind::Album => {
            let Album { folder, tracks } = album(client, storefront, &id).await?;
            let folder = config.downloads_dir.join(folder);
            create_output_dir(folder.clone()).await?;
            let context = |index: usize| {
                format!(
                    "album {id}, track {}/{} ({})",
                    index + 1,
                    tracks.len(),
                    tracks[index].0
                )
            };
            let (staged_tx, staged_rx) = mpsc::channel();
            let fetch = async {
                let staged_tx = staged_tx;
                let capacity = Counter::new(1);
                for (index, (id, title)) in tracks.iter().enumerate() {
                    let slot = capacity.acquire().await;
                    let track = fetch_track(
                        config,
                        client,
                        base,
                        (id, title),
                        prefer_quality,
                        &folder,
                        true,
                    )
                    .await;
                    let failed = track.is_err();
                    if staged_tx.send((index, track, slot)).is_err() || failed {
                        break;
                    }
                }
                Ok(())
            };
            let finish = async {
                let staged_rx = staged_rx;
                let mut paths = Vec::with_capacity(tracks.len());
                while let Some((index, track, slot)) = staged_rx.recv().await {
                    drop(slot);
                    let track = track.with_context(|| context(index))?;
                    let upload = config.upload_to_netease && track.1.is_some();
                    let path = finish_track(config, client, base, &tracks[index].0, track)
                        .await
                        .with_context(|| context(index))?;
                    if upload {
                        upload::enqueue(config, &path).await;
                    }
                    paths.push(path);
                }
                Ok::<_, anyhow::Error>(paths)
            };
            let (_, paths) = try_join(fetch, finish).await?;
            Ok(Output::Album { paths })
        }
    }
}

async fn create_output_dir(folder: PathBuf) -> Result<()> {
    spawn_blocking(move || fs::create_dir_all(folder)).await??;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioFormat {
    Alac,
    Aac,
    Eac3,
    Ac3,
}

fn output_path(folder: &Path, name: &str, format: AudioFormat, to_flac: bool) -> PathBuf {
    let suffix = match format {
        AudioFormat::Alac if to_flac => ".flac",
        AudioFormat::Alac => "-alac.m4a",
        AudioFormat::Aac => "-aac.m4a",
        AudioFormat::Eac3 => "-eac3.m4a",
        AudioFormat::Ac3 => "-ac3.m4a",
    };
    folder.join(format!("{name}{suffix}"))
}

fn select_variant(
    master: &MasterPlaylist,
    prefer_quality: bool,
    prefer_dolby: bool,
) -> Result<(&str, AudioFormat)> {
    master
        .variants
        .iter()
        .filter(|variant| !variant.is_i_frame)
        .filter_map(|variant| {
            let (priority, format) = variant
                .codecs
                .as_ref()?
                .split(',')
                .filter_map(|codec| match codec.trim() {
                    "ec-3" | "ec+3" if prefer_dolby => Some((3, AudioFormat::Eac3)),
                    "ac-3" if prefer_dolby => Some((2, AudioFormat::Ac3)),
                    "alac" => Some((u8::from(prefer_quality), AudioFormat::Alac)),
                    "mp4a.40.2" | "mp4a.40.5" | "mp4a.40.29" | "mp4a.40.42" => {
                        Some((u8::from(!prefer_quality), AudioFormat::Aac))
                    }
                    _ => None,
                })
                .max_by_key(|(priority, _)| *priority)?;
            let rendition = master
                .alternatives
                .iter()
                .filter(|item| {
                    item.media_type == AlternativeMediaType::Audio
                        && variant.audio.as_ref() == Some(&item.group_id)
                })
                .filter_map(|item| {
                    let joc = format == AudioFormat::Eac3
                        && item
                            .channels
                            .as_deref()
                            .is_some_and(|channels| channels.ends_with("/JOC"));
                    Some(((joc, item.default), item.uri.as_deref()?))
                })
                .max_by_key(|(key, _)| *key);
            let ((joc, _), uri) = rendition.unwrap_or(((false, false), &variant.uri));
            let bandwidth = if prefer_quality || priority >= 2 {
                variant.bandwidth
            } else {
                u64::MAX - variant.bandwidth
            };
            (!uri.is_empty()).then_some(((priority, joc, bandwidth), uri, format))
        })
        .max_by_key(|(key, _, _)| *key)
        .map(|(_, uri, format)| (uri, format))
        .context("no supported audio variant available")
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
    let body = response
        .body()
        .limit(8 << 20)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    Ok(terminate_last_line(body))
}

/// m3u8-rs mis-parses a playlist whose last line lacks a newline: Apple's
/// master playlists end with a bare comment, which then replaces the last
/// variant's URI.
fn terminate_last_line(body: Bytes) -> Bytes {
    if body.is_empty() || body.ends_with(b"\n") {
        return body;
    }
    let mut terminated = BytesMut::with_capacity(body.len() + 1);
    terminated.extend_from_slice(&body);
    terminated.extend_from_slice(b"\n");
    terminated.freeze()
}

fn media_url(url: Url) -> Result<Url> {
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none(),
        "invalid media URL"
    );
    Ok(url)
}

type ByteSpan = (u64, NonZeroU64);

struct MediaPart {
    url: Rc<str>,
    range: Option<ByteSpan>,
}

impl MediaPart {
    fn new(url: Rc<str>, range: Option<&ByteRange>, previous: Option<&Self>) -> Result<Self> {
        let range = range
            .map(|range| {
                let start = range
                    .offset
                    .or_else(|| {
                        let (start, len) = previous.filter(|part| part.url == url)?.range?;
                        start.checked_add(len.get())
                    })
                    .context("missing byte range offset")?;
                let len = NonZeroU64::new(range.length).context("empty byte range")?;
                start
                    .checked_add(len.get())
                    .context("byte range overflow")?;
                Ok::<_, anyhow::Error>((start, len))
            })
            .transpose()?;
        Ok(Self { url, range })
    }

    fn merge(&mut self, next: &Self) -> bool {
        if let (Some((start, len)), Some((next_start, next_len))) = (self.range, next.range)
            && self.url == next.url
            && start + len.get() == next_start
            && let Some(total) = len.checked_add(next_len.get())
            && total.get() <= MAX_MERGED_RANGE
        {
            self.range = Some((start, total));
            true
        } else {
            false
        }
    }

    async fn request(&self, client: &Client) -> Result<ClientResponse> {
        let mut request = client.get(self.url.as_ref()).timeout(MEDIA_IDLE);
        if let Some((start, len)) = self.range {
            request = request.header(
                header::RANGE,
                format!("bytes={start}-{}", start + len.get() - 1),
            );
        }
        let response = request.send().await.map_err(|e| anyhow!("{e}"))?;
        if let Some((start, len)) = self.range {
            ensure!(
                response.status().as_u16() == 206,
                "media server ignored range"
            );
            let prefix = format!("bytes {start}-{}/", start + len.get() - 1);
            ensure!(
                response
                    .header(header::CONTENT_RANGE)
                    .is_some_and(|value| value.as_bytes().starts_with(prefix.as_bytes())),
                "incorrect Content-Range"
            );
        } else {
            ensure!(
                response.status().as_u16() == 200,
                "media HTTP {}",
                response.status()
            );
        }
        Ok(response)
    }
}

type MediaFile = Arc<Mutex<(NamedTempFile, u64)>>;

async fn write_media(file: &MediaFile, offset: u64, mut block: BytesMut) -> Result<BytesMut> {
    let file = file.clone();
    spawn_blocking(move || {
        let (file, position) = &mut *file.lock().map_err(|_| anyhow!("media writer failed"))?;
        if *position != offset {
            file.seek(SeekFrom::Start(offset))?;
        }
        file.write_all(&block)?;
        *position = offset + block.len() as u64;
        block.clear();
        Ok(block)
    })
    .await?
}

async fn transfer_part(
    response: ClientResponse,
    expected: Option<NonZeroU64>,
    offset: u64,
    file: &MediaFile,
) -> Result<u64> {
    let mut payload = response.take_payload();
    let mut block = BytesMut::with_capacity(IO_BUFFER);
    let mut position = offset;
    let mut bytes = 0u64;
    while let Some(chunk) = timeout(MEDIA_IDLE, payload.next())
        .await
        .map_err(|_| anyhow!("media download stalled"))?
    {
        let chunk = chunk.map_err(|e| anyhow!("{e}"))?;
        bytes = bytes
            .checked_add(chunk.len() as u64)
            .context("media length overflow")?;
        offset
            .checked_add(bytes)
            .context("media position overflow")?;
        ensure!(
            expected.is_none_or(|size| bytes <= size.get()),
            "media segment exceeds byte range"
        );
        let mut input = chunk.as_ref();
        while !input.is_empty() {
            let (head, tail) = input.split_at(input.len().min(IO_BUFFER - block.len()));
            block.extend_from_slice(head);
            input = tail;
            if block.len() == IO_BUFFER {
                block = write_media(file, position, block).await?;
                position += IO_BUFFER as u64;
            }
        }
    }
    ensure!(
        bytes > 0 && expected.is_none_or(|size| bytes == size.get()),
        "incomplete media segment"
    );
    if !block.is_empty() {
        write_media(file, position, block).await?;
    }
    Ok(bytes)
}

fn media_parts(media: &Url, list: &MediaPlaylist) -> Result<Vec<MediaPart>> {
    let init = list
        .segments
        .first()
        .and_then(|segment| segment.map.as_ref())
        .context("expected fragmented MP4 audio")?;
    let range = init.byte_range.as_ref().map(|range| ByteRange {
        length: range.length,
        offset: Some(range.offset.unwrap_or(0)),
    });
    let mut parts = Vec::new();
    let mut previous_uri = "";
    let mut url: Rc<str> = Rc::from("");
    let mut push = |uri, range: Option<&ByteRange>| -> Result<()> {
        if uri != previous_uri || parts.is_empty() {
            url = Rc::from(media_url(media.join(uri)?)?.as_str());
            previous_uri = uri;
        }
        let part = MediaPart::new(url.clone(), range, parts.last())?;
        if !parts
            .last_mut()
            .is_some_and(|previous| previous.merge(&part))
        {
            parts.push(part);
        }
        Ok(())
    };
    push(init.uri.as_str(), range.as_ref())?;
    for segment in &list.segments {
        ensure!(
            segment.map.as_ref().is_none_or(|map| map == init),
            "multiple MP4 initialization sections"
        );
        push(segment.uri.as_str(), segment.byte_range.as_ref())?;
    }
    Ok(parts)
}

async fn download_media(
    client: &Client,
    media: &Url,
    list: &MediaPlaylist,
    file: NamedTempFile,
    concurrency: NonZeroUsize,
) -> Result<NamedTempFile> {
    let parts = media_parts(media, list)?;
    let file = Arc::new(Mutex::new((file, 0)));
    let mut offset = 0u64;
    for group in parts.chunk_by(|a, b| a.range.is_some() == b.range.is_some()) {
        if group[0].range.is_none() {
            let mut responses = stream::iter(group)
                .map(|part| part.request(client))
                .buffered(concurrency.get());
            while let Some(response) = responses.next().await {
                offset += transfer_part(response?, None, offset, &file).await?;
            }
        } else {
            let mut pending = stream::iter(group)
                .map(|part| {
                    let file = &file;
                    let start = offset;
                    let expected = part.range.unwrap().1;
                    let end = start.checked_add(expected.get());
                    offset = end.unwrap_or(start);
                    async move {
                        end.context("media length overflow")?;
                        transfer_part(part.request(client).await?, Some(expected), start, file)
                            .await
                    }
                })
                .buffer_unordered(concurrency.get());
            while let Some(result) = pending.next().await {
                result?;
            }
        }
    }
    let (file, _) = Arc::into_inner(file)
        .context("media writer still running")?
        .into_inner()
        .map_err(|_| anyhow!("media writer failed"))?;
    Ok(file)
}

fn fairplay_keys(body: &[u8]) -> Result<Vec<&str>> {
    let text = std::str::from_utf8(body).context("invalid HLS playlist encoding")?;
    let mut uris = Vec::new();
    let mut encrypted = false;
    for line in text.lines().map(str::trim) {
        let Some(attributes) = line.strip_prefix("#EXT-X-KEY:") else {
            continue;
        };
        let mut method = None;
        let mut uri = None;
        let mut format = None;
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
            if uris.is_empty() {
                uris.push(fairplay::PREFETCH_URI);
            }
            if !uris.contains(&uri) {
                uris.push(uri);
            }
        }
    }
    ensure!(!encrypted || !uris.is_empty(), "unsupported HLS encryption");
    Ok(uris)
}

struct StagedTrack {
    file: NamedTempFile,
    key_uris: Vec<Box<str>>,
    to_flac: bool,
}

type PreparedTrack = (PathBuf, Option<StagedTrack>);

async fn track_media(
    client: &Client,
    base: &Url,
    id: &str,
    prefer_quality: bool,
    prefer_dolby: bool,
) -> Result<(Url, AudioFormat)> {
    let master_url = media_url(wrapper::manifest(base, client, id).await?)?;
    let master = parse_master_playlist_res(&playlist(client, &master_url).await?)
        .map_err(|_| anyhow!("invalid master playlist"))?;
    let (uri, format) = select_variant(&master, prefer_quality, prefer_dolby)?;
    Ok((media_url(master_url.join(uri)?)?, format))
}

async fn fetch_track(
    config: &Config,
    client: &Client,
    base: &Url,
    (id, title): (&str, &str),
    prefer_quality: bool,
    folder: &Path,
    reuse_existing: bool,
) -> Result<PreparedTrack> {
    if reuse_existing && !config.prefer_dolby {
        let preferred = if prefer_quality {
            AudioFormat::Alac
        } else {
            AudioFormat::Aac
        };
        let path = output_path(folder, title, preferred, config.to_flac);
        if path.is_file() {
            return Ok((path, None));
        }
    }
    let (media, format) =
        track_media(client, base, id, prefer_quality, config.prefer_dolby).await?;
    let to_flac = config.to_flac && format == AudioFormat::Alac;
    let path = output_path(folder, title, format, to_flac);
    match path.metadata() {
        Ok(meta) if reuse_existing && meta.is_file() => return Ok((path, None)),
        Ok(_) => anyhow::bail!("output already exists: {}", path.display()),
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
        Err(_) => {}
    }
    let (list, key_uris) = {
        let body = playlist(client, &media).await?;
        let keys = fairplay_keys(&body)?.into_iter().map(Box::from).collect();
        let list =
            parse_media_playlist_res(&body).map_err(|_| anyhow!("invalid media playlist"))?;
        (list, keys)
    };
    ensure!(
        list.end_list && !list.segments.is_empty(),
        "expected a complete track playlist"
    );
    let folder = folder.to_owned();
    let file = spawn_blocking(move || NamedTempFile::new_in(folder)).await??;
    let file = download_media(client, &media, &list, file, config.download_concurrency).await?;
    Ok((
        path,
        Some(StagedTrack {
            file,
            key_uris,
            to_flac,
        }),
    ))
}

async fn finish_track(
    config: &Config,
    client: &Client,
    base: &Url,
    id: &str,
    (dest, staged): PreparedTrack,
) -> Result<PathBuf> {
    let Some(StagedTrack {
        mut file,
        key_uris,
        to_flac,
    }) = staged
    else {
        return Ok(dest);
    };
    let decryption = if key_uris.is_empty() {
        None
    } else {
        let (returned, plan) = spawn_blocking(move || {
            let plan =
                fairplay_mp4::Plan::read(file.as_file_mut()).context("parse encrypted MP4")?;
            Ok::<_, anyhow::Error>((file, plan))
        })
        .await??;
        file = returned;
        let mut keys = HashMap::new();
        for description in plan.descriptions() {
            let uri = key_uris
                .get((description.get() - 1) as usize)
                .context("missing FairPlay URI for MP4 sample description")?;
            keys.insert(description, wrapper::key(base, client, id, uri).await?);
        }
        Some((plan, keys))
    };
    if let Some((plan, keys)) = decryption {
        file = spawn_blocking(move || {
            plan.decrypt(file.as_file_mut(), &keys)
                .context("decrypt FairPlay audio samples")?;
            Ok::<_, anyhow::Error>(file)
        })
        .await??;
    }
    let ffmpeg = config.ffmpeg.clone();
    let level = config.flac_compression_level;
    let remove_tags = config.remove_all_tags;
    spawn_blocking(move || {
        let parent = dest
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if to_flac {
            let _encoder = FLAC_ENCODER
                .lock()
                .map_err(|_| anyhow!("FLAC encoder failed"))?;
            file = flac::encode(&ffmpeg, level, remove_tags, file.path(), parent)?;
        } else if remove_tags {
            file = flac::strip_tags(&ffmpeg, file.path(), parent)?;
        }
        file.as_file().sync_all()?;
        file.persist_noclobber(&dest)?;
        Ok(dest)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_variant_keeps_its_uri_without_a_trailing_newline() {
        let playlist = Bytes::from_static(
            br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=200,CODECS="mp4a.40.2"
aac.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000,CODECS="alac"
alac.m3u8

#P557110454 A1678942946 audio songEnhanced"#,
        );
        let master = parse_master_playlist_res(&terminate_last_line(playlist)).unwrap();
        assert_eq!(
            select_variant(&master, true, false).unwrap(),
            ("alac.m3u8", AudioFormat::Alac)
        );
    }

    #[test]
    fn dolby_preference_takes_priority_over_ordinary_quality() {
        let playlist = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="atmos",NAME="Atmos",URI="atmos.m3u8",CHANNELS="16/JOC"
#EXT-X-STREAM-INF:BANDWIDTH=500,CODECS="ec-3",AUDIO="atmos"
fallback.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=700,CODECS="ec-3"
eac3.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=800,CODECS="ac-3"
ac3.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000,CODECS="alac"
alac.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=200,CODECS="mp4a.40.2"
aac.m3u8
"#;
        let mut master = parse_master_playlist_res(playlist).unwrap();
        for prefer_quality in [true, false] {
            assert_eq!(
                select_variant(&master, prefer_quality, true).unwrap(),
                ("atmos.m3u8", AudioFormat::Eac3)
            );
        }
        master.variants.drain(..2);
        assert_eq!(
            select_variant(&master, false, true).unwrap(),
            ("ac3.m3u8", AudioFormat::Ac3)
        );
        master.variants.remove(0);
        assert_eq!(
            select_variant(&master, false, true).unwrap(),
            ("aac.m3u8", AudioFormat::Aac)
        );
        assert_eq!(
            output_path(Path::new("album"), "intro", AudioFormat::Eac3, true),
            Path::new("album").join("intro-eac3.m4a")
        );
    }

    #[test]
    fn quality_preference_ranks_formats_and_falls_back_to_available_audio() {
        let playlist = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=2000,CODECS="alac"
alac-high.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000,CODECS="alac"
alac-low.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=256,CODECS="mp4a.40.2"
aac-high.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=64,CODECS="mp4a.40.5"
aac-low.m3u8
"#;
        let mut master = parse_master_playlist_res(playlist).unwrap();
        assert_eq!(
            select_variant(&master, true, false).unwrap(),
            ("alac-high.m3u8", AudioFormat::Alac)
        );
        assert_eq!(
            select_variant(&master, false, false).unwrap(),
            ("aac-low.m3u8", AudioFormat::Aac)
        );
        master.variants.drain(..2);
        let (uri, format) = select_variant(&master, true, false).unwrap();
        assert_eq!(uri, "aac-high.m3u8");
        assert_eq!(
            output_path(Path::new("album"), "intro", format, true),
            Path::new("album").join("intro-aac.m4a")
        );
        let mut master = parse_master_playlist_res(playlist).unwrap();
        master.variants.truncate(2);
        assert_eq!(
            select_variant(&master, false, false).unwrap(),
            ("alac-low.m3u8", AudioFormat::Alac)
        );
    }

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
        let end_requested = Arc::new(AtomicBool::new(false));
        let server = test::server(async move |_| {
            let first_segment_requested = first_segment_requested.clone();
            let end_requested = end_requested.clone();
            App::new().service(
                web::resource("/{file}").to(async move |request: HttpRequest| {
                    let range = request.headers().get(header::RANGE).map(|v| v.as_bytes());
                    let (content_range, bytes) = match (request.path(), range) {
                        ("/media.mp4", Some(b"bytes=0-6")) => {
                            while !first_segment_requested.load(Ordering::Relaxed) {
                                sleep(Duration::from_millis(10)).await;
                            }
                            ("bytes 0-6/7", "initseg")
                        }
                        ("/other.mp4", Some(b"bytes=0-2")) => {
                            first_segment_requested.store(true, Ordering::Relaxed);
                            ("bytes 0-2/3", "new")
                        }
                        ("/tail.mp4", None) => {
                            while !end_requested.load(Ordering::Relaxed) {
                                sleep(Duration::from_millis(10)).await;
                            }
                            return HttpResponse::Ok().body("tail");
                        }
                        ("/end.mp4", None) => {
                            end_requested.store(true, Ordering::Relaxed);
                            return HttpResponse::Ok().body("end");
                        }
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
#EXT-X-BYTERANGE:3@0
other.mp4
#EXTINF:1,
tail.mp4
#EXTINF:1,
end.mp4
#EXT-X-ENDLIST
"#,
        )
        .map_err(|_| anyhow!("invalid test playlist"))?;
        let output = timeout(
            Duration::from_secs(5),
            download_media(
                &Client::new(),
                &Url::parse(&server.url("/playlist.m3u8"))?,
                &list,
                NamedTempFile::new()?,
                NonZeroUsize::new(2).unwrap(),
            ),
        )
        .await
        .map_err(|_| anyhow!("HLS parts did not download concurrently"))??;
        assert_eq!(fs::read(output.path())?, b"initsegnewtailend");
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
            Source { storefront, id, kind: SourceKind::Song(Some(album)) }
                if storefront == *b"us" && id.as_ref() == "34" && album.as_ref() == "12"
        ));
        assert!(matches!(
            source("https://music.apple.com/us/song/title/56").unwrap(),
            Source { id, kind: SourceKind::Song(None), .. } if id.as_ref() == "56"
        ));
        assert!(matches!(
            source("https://music.apple.com/cn/album/title/12").unwrap(),
            Source { storefront, id, kind: SourceKind::Album } if storefront == *b"cn" && id.as_ref() == "12"
        ));
        assert!(source("https://example.org/us/song/title/12").is_err());
    }

    #[test]
    fn album_names_preserve_track_order_and_prevent_filename_collisions() {
        let page = Url::parse("https://music.apple.com/cn/album/12").unwrap();
        let html = r#"
            <head>
                <meta property="music:song_count" content="2">
                <meta property="music:song" content="/cn/song/56">
                <meta property="music:song" content="/cn/album/12?i=34&amp;l=en">
                <meta property="music:song" content="/cn/song/56">
                <meta property="music:song" content="/cn/album/99?i=8">
                <meta property="music:song" content="https://example.org/cn/song/9">
                <script type="application/ld+json">
                {"@type":"MusicAlbum","name":"XXX","byArtist":[{"name":"陈立"}],"tracks":[
                    {"name":"intro","url":"/cn/song/56"},
                    {"name":"Intro","url":"/cn/song/34"}
                ]}
                </script>
            </head>
            <body><a href="/cn/song/7">Recommendation</a></body>
        "#;
        let album = album_details(&Html::parse_document(html), &page, *b"cn", "12").unwrap();
        assert_eq!(album.folder, "陈立-XXX");
        assert_eq!(
            album.tracks,
            [
                (Box::<str>::from("56"), "intro".to_owned()),
                (Box::from("34"), "Intro-34".to_owned())
            ]
        );
        assert_eq!(
            output_path(
                Path::new(&album.folder),
                &album.tracks[0].1,
                AudioFormat::Alac,
                true
            ),
            Path::new("陈立-XXX").join("intro.flac")
        );
        assert_eq!(safe_name(" ../CON: /a\\b ", 180), "_CON_ _a_b");
        assert_eq!(safe_name("CON.txt", 180), "_CON.txt");
        assert_eq!(safe_name("..", 180), "");
        let compilation = html.replace(r#"[{"name":"陈立"}]"#, "[]").replace(
            "<body>",
            r#"<body><div data-testid="product-subtitles">群星</div>"#,
        );
        assert_eq!(
            album_details(&Html::parse_document(&compilation), &page, *b"cn", "12")
                .unwrap()
                .folder,
            "群星-XXX"
        );
        assert!(album_details(&Html::parse_document(""), &page, *b"cn", "12").is_err());
        assert!(
            album_details(
                &Html::parse_document(&html.replace("content=\"2\"", "content=\"3\"")),
                &page,
                *b"cn",
                "12"
            )
            .is_err()
        );
    }
}
