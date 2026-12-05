use crate::{config::Config, fairplay, fairplay_mp4, flac, wrapper};
use anyhow::{Context, Result, anyhow, ensure};
use clap::ValueEnum;
use futures_util::{StreamExt, future::try_join, stream};
use indexmap::IndexSet;
use m3u8_rs::{ByteRange, MediaPlaylist, parse_master_playlist_res, parse_media_playlist_res};
use ntex::{
    client::{Client, ClientResponse},
    http::header,
    rt::spawn_blocking,
    time::timeout,
    util::{Bytes, BytesMut},
};
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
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

#[derive(Clone, Copy, Default, Deserialize, ValueEnum)]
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
    Album { storefront: [u8; 2], id: Box<str> },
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
        .context("invalid storefront")?;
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
                storefront: storefront.map(|byte| byte.to_ascii_lowercase()),
                id: id.into(),
            })
        }
        _ => Err(anyhow!("expected a song or album link")),
    }
}

fn album_track_ids(body: &str, page: &Url, storefront: &str, album: &str) -> Result<Vec<Box<str>>> {
    static METADATA: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse("meta[property][content]").expect("valid meta selector"));
    let html = Html::parse_document(body);
    let head = html
        .root_element()
        .child_elements()
        .find(|element| element.value().name() == "head")
        .context("Apple Music album has no head")?;
    let mut ids = IndexSet::new();
    let mut track_count = None;
    for meta in head.select(&METADATA) {
        let tag = meta.value();
        let content = tag.attr("content").expect("selector requires content");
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
        if let Ok(Source::Song(id)) = source_url(&url) {
            ids.insert(id);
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
    Ok(ids.into_iter().collect())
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
                    if region == storefront.as_bytes() && album.as_ref() == id),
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
    client: &Client,
    base: &Url,
    source: Source,
    codec: Codec,
) -> Result<Output> {
    let encode = (matches!(codec, Codec::Alac) && config.to_flac)
        .then_some((config.ffmpeg.as_path(), config.flac_compression_level));
    match source {
        Source::Song(id) => {
            let path = output_path(&config.downloads_dir, &id, codec, encode.is_some());
            ensure!(
                !path.try_exists()?,
                "output already exists: {}",
                path.display()
            );
            create_output_dir(config.downloads_dir.clone()).await?;
            let staged =
                fetch_track(config, client, base, &id, codec, &config.downloads_dir).await?;
            finish_track(client, base, &id, staged, &path, encode).await?;
            Ok(Output::Song { path })
        }
        Source::Album { storefront, id } => {
            let tracks = album_tracks(client, std::str::from_utf8(&storefront)?, &id).await?;
            let folder = config.downloads_dir.join(id.as_ref());
            let paths: Vec<_> = tracks
                .iter()
                .map(|track| output_path(&folder, track, codec, encode.is_some()))
                .collect();
            let pending = |(index, path): (usize, &PathBuf)| match path.metadata() {
                Ok(meta) if meta.is_file() => None,
                Ok(_) => Some(Err(anyhow!("output already exists: {}", path.display()))),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Some(Ok(index)),
                Err(error) => Some(Err(error.into())),
            };
            let mut jobs = paths.iter().enumerate().filter_map(pending);
            let context = |index: usize| {
                format!(
                    "album {id}, track {}/{} ({})",
                    index + 1,
                    paths.len(),
                    tracks[index]
                )
            };
            let fetch = async |job: Result<usize>| {
                let index = job?;
                let staged = fetch_track(config, client, base, &tracks[index], codec, &folder)
                    .await
                    .with_context(|| context(index))?;
                Ok::<_, anyhow::Error>((index, staged))
            };
            let finish = async |(index, staged): (usize, StagedTrack)| {
                finish_track(client, base, &tracks[index], staged, &paths[index], encode)
                    .await
                    .with_context(|| context(index))
            };
            if let Some(first) = jobs.next() {
                let first = first?;
                create_output_dir(folder.clone()).await?;
                let mut staged = fetch(Ok(first)).await?;
                for next in jobs {
                    let (_, fetched) =
                        try_join(finish(staged), async { Ok(fetch(next).await) }).await?;
                    staged = fetched?;
                }
                finish(staged).await?;
            }
            Ok(Output::Album { paths })
        }
    }
}

async fn create_output_dir(folder: PathBuf) -> Result<()> {
    spawn_blocking(move || fs::create_dir_all(folder)).await??;
    Ok(())
}

fn output_path(folder: &Path, id: &str, codec: Codec, flac: bool) -> PathBuf {
    let suffix = match (codec, flac) {
        (Codec::Alac, true) => "alac.flac",
        (Codec::Alac, false) => "alac.m4a",
        (Codec::Aac, _) => "aac.m4a",
    };
    folder.join(format!("{id}-{suffix}"))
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
}

async fn fetch_track(
    config: &Config,
    client: &Client,
    base: &Url,
    id: &str,
    codec: Codec,
    folder: &Path,
) -> Result<StagedTrack> {
    let master_url = media_url(wrapper::manifest(base, client, id).await?)?;
    let media = {
        let master = parse_master_playlist_res(&playlist(client, &master_url).await?)
            .map_err(|_| anyhow!("invalid master playlist"))?;
        let codec = match codec {
            Codec::Alac => "alac",
            Codec::Aac => "mp4a.40.2",
        };
        let variant = master
            .variants
            .iter()
            .filter(|variant| {
                variant
                    .codecs
                    .as_deref()
                    .unwrap_or_default()
                    .split(',')
                    .any(|value| value.trim() == codec)
            })
            .max_by_key(|variant| variant.bandwidth)
            .context("requested codec unavailable")?;
        media_url(master_url.join(&variant.uri)?)?
    };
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
    Ok(StagedTrack { file, key_uris })
}

async fn finish_track(
    client: &Client,
    base: &Url,
    id: &str,
    StagedTrack { mut file, key_uris }: StagedTrack,
    dest: &Path,
    encode: Option<(&Path, u8)>,
) -> Result<()> {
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
    let dest = dest.to_owned();
    let encode = encode.map(|(ffmpeg, level)| (ffmpeg.to_owned(), level));
    spawn_blocking(move || {
        if let Some((ffmpeg, level)) = encode {
            let _encoder = FLAC_ENCODER
                .lock()
                .map_err(|_| anyhow!("FLAC encoder failed"))?;
            let parent = dest
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            file = flac::encode(&ffmpeg, level, file.path(), parent)?;
        }
        file.as_file().sync_all()?;
        file.persist_noclobber(dest)?;
        Ok(())
    })
    .await?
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
            Source::Song(id) if id.as_ref() == "34"
        ));
        assert!(matches!(
            source("https://music.apple.com/us/song/title/56").unwrap(),
            Source::Song(id) if id.as_ref() == "56"
        ));
        assert!(matches!(
            source("https://music.apple.com/cn/album/title/12").unwrap(),
            Source::Album { storefront, id } if storefront == *b"cn" && id.as_ref() == "12"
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
