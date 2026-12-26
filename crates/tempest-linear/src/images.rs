//! Downloading the images an issue shows, with Tempest's own sign-in, for
//! [`tempest_core::issue::images`] to save where the issue's agent finds them.

use std::time::{Duration, Instant};

use tempest_core::config::IssueTracker;
use tempest_core::issue::images::{MAX_IMAGES, images_in};
use tempest_core::issue::{DownloadedImages, IssueDetail};

use crate::api::LinearClient;
use crate::credentials::Credentials;
use crate::{Result, http};

/// The largest image downloaded, which is also the largest ptrack takes.
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

/// No image is begun after this much time or data. An agent is waiting.
const MAX_TIME: Duration = Duration::from_secs(60);
const MAX_TOTAL_BYTES: usize = 100 * 1024 * 1024;

impl LinearClient {
    /// The images in an issue's description and comments that the tracker
    /// keeps, or why one could not be had. Images elsewhere on the web are left
    /// out: their addresses are in the text and need no sign-in, and Tempest
    /// does not fetch whatever address an issue names.
    pub fn download_images(&self, issue: &IssueDetail) -> DownloadedImages {
        let client = self.on_server_of(&issue.url);
        let images: Vec<_> = images_in(issue)
            .into_iter()
            .filter_map(|image| Some((client.file_address(&image.url)?, image)))
            .collect();
        if images.is_empty() {
            return DownloadedImages::default();
        }
        let started = Instant::now();
        let mut total = 0;
        let mut credentials = client.credentials();
        let downloaded = images.into_iter().enumerate().map(|(index, (address, image))| {
            let data = if index >= MAX_IMAGES {
                Err(format!("only the first {MAX_IMAGES} images are downloaded"))
            } else if started.elapsed() > MAX_TIME || total > MAX_TOTAL_BYTES {
                Err("the images before it took too long or were too large".to_owned())
            } else {
                match &mut credentials {
                    Ok(credentials) => {
                        client.download(credentials, &address).map_err(|error| error.to_string())
                    }
                    Err(error) => Err(error.to_string()),
                }
            };
            total += data.as_ref().map_or(0, Vec::len);
            (image, data)
        });
        DownloadedImages(downloaded.collect())
    }

    /// Where to download a file the tracker keeps, from its address in an
    /// issue. `None` for any other address: the sign-in goes along.
    fn file_address(&self, url: &str) -> Option<String> {
        match self.tracker() {
            IssueTracker::Linear => {
                let path = url.strip_prefix(self.auth().endpoints().files.as_str())?;
                path.starts_with('/').then(|| url.to_owned())
            }
            IssueTracker::Ptrack => {
                let server = self.server.as_deref()?;
                let id = url.strip_prefix(server).unwrap_or(url).strip_prefix("/images/")?;
                let is_id = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric());
                is_id.then(|| format!("{server}/images/{id}"))
            }
        }
    }

    /// One file, refreshing the sign-in once if it is refused. Connected
    /// through Claude there is none to send, and Linear's connector signs the
    /// address instead, for a few minutes.
    fn download(&self, credentials: &mut Credentials, address: &str) -> Result<Vec<u8>> {
        for attempt in 0..2 {
            let authorization = Some(credentials.authorization()).filter(|text| !text.is_empty());
            let (status, data) =
                http::get_file(self.tracker(), address, authorization.as_deref(), MAX_IMAGE_BYTES)?;
            match status {
                200 => return Ok(data),
                401 if attempt == 0 && authorization.is_some() => {
                    *credentials = self.auth().after_refusal(credentials, "HTTP 401")?;
                }
                status => return Err(self.api_error(format!("HTTP {status}"))),
            }
        }
        unreachable!("the loop returns on its second pass")
    }
}
