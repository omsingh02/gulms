use colored::*;
use indicatif::{ProgressBar, ProgressStyle};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::categorizer::sanitize_filename;
use crate::http;
use crate::models::{Config, Material};
use crate::sync::NOT_SIGNED_IN;

pub fn attach_token(url: &str, token: &str) -> String {
    if url.contains("token=") {
        return url.to_string();
    }
    let sep = if url.contains('?') { "&" } else { "?" };
    format!("{}{}{}={}", url, sep, "token", token)
}

/// Download a material into memory (used for slide analysis and note export).
pub fn fetch_bytes(
    material: &Material,
    config: &Config,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let fileurl = material
        .fileurl
        .as_deref()
        .ok_or("No file URL available for this material")?;
    let token = config.token.as_deref().ok_or(NOT_SIGNED_IN)?;

    let mut response =
        http::with_retries(|| http::agent().get(&attach_token(fileurl, token)).call())?;
    let mut bytes = Vec::with_capacity(material.filesize as usize);
    response.body_mut().as_reader().read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Download to disk. `file_name` replaces the stored name (e.g. a canonical lecture name).
pub fn download_material(
    material: &Material,
    config: &Config,
    dest_override: Option<&Path>,
    show_progress: bool,
    file_name: Option<&str>,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let fileurl = material
        .fileurl
        .as_deref()
        .ok_or("No file URL available for this material")?;

    let base_dest = match dest_override {
        Some(d) => d.to_path_buf(),
        None => material_dir(material, config),
    };

    fs::create_dir_all(&base_dest)?;

    if material.is_url() {
        let raw_name = file_name.unwrap_or(&material.filename);
        let clean_fname = sanitize_filename(raw_name);
        let final_fname = if clean_fname.ends_with(".html") || clean_fname.ends_with(".htm") {
            clean_fname
        } else {
            format!("{}.html", clean_fname)
        };
        let target_path = base_dest.join(&final_fname);

        if target_path.is_file() {
            if show_progress {
                println!(
                    "{} {} {}",
                    "•".dimmed(),
                    "Already downloaded:".dimmed(),
                    target_path.display().to_string().cyan()
                );
            }
            return Ok(target_path);
        }

        if show_progress {
            println!(
                "{} Saving link for {} ({})",
                "⬇".cyan().bold(),
                final_fname.bold(),
                material.size_human().dimmed()
            );
        }

        let escaped_url = fileurl
            .replace('&', "&amp;")
            .replace('"', "&quot;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let escaped_title = material
            .name
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let html_content = format!(
            "<!DOCTYPE html>\n<html>\n<head>\n  <meta charset=\"utf-8\">\n  <meta http-equiv=\"refresh\" content=\"0; url={escaped_url}\">\n  <title>{escaped_title}</title>\n</head>\n<body>\n  <p>Redirecting to <a href=\"{escaped_url}\">{escaped_title}</a>...</p>\n</body>\n</html>\n"
        );

        let temp_path = base_dest.join(format!(".{}.part", final_fname));
        fs::write(&temp_path, html_content)?;
        fs::rename(&temp_path, &target_path)?;

        if show_progress {
            println!(
                "{} Saved to: {}",
                "✓".green().bold(),
                target_path.display().to_string().bold()
            );
        }
        return Ok(target_path);
    }

    let token = config.token.as_deref().ok_or(NOT_SIGNED_IN)?;
    let target_url = attach_token(fileurl, token);

    let clean_fname = sanitize_filename(file_name.unwrap_or(&material.filename));
    let target_path = base_dest.join(&clean_fname);

    // Skip the download if an identical copy is already on disk
    let is_cached = if material.filesize > 0 {
        fs::metadata(&target_path).is_ok_and(|meta| meta.len() == material.filesize)
    } else {
        fs::metadata(&target_path).is_ok_and(|meta| meta.len() > 0)
    };
    if is_cached {
        if show_progress {
            println!(
                "{} {} {}",
                "•".dimmed(),
                "Already downloaded:".dimmed(),
                target_path.display().to_string().cyan()
            );
        }
        return Ok(target_path);
    }

    if show_progress {
        println!(
            "{} Downloading {} ({})",
            "⬇".cyan().bold(),
            clean_fname.bold(),
            material.size_human().dimmed()
        );
    }

    let mut response = http::with_retries(|| http::agent().get(&target_url).call())?;

    let total_bytes = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(material.filesize);

    let pb = if show_progress {
        let p = if total_bytes > 0 {
            ProgressBar::new(total_bytes)
        } else {
            ProgressBar::new_spinner()
        };
        p.set_style(
            ProgressStyle::default_bar()
                .template("{spinner:.green} [{elapsed_precise}] [{bar:30.cyan/blue}] {bytes}/{total_bytes} ({eta})")
                .unwrap_or_else(|_| ProgressStyle::default_bar())
                .progress_chars("━╸ "),
        );
        Some(p)
    } else {
        None
    };

    let temp_path = base_dest.join(format!(".{}.part", clean_fname));
    let copied = (|| -> std::io::Result<()> {
        let mut file = File::create(&temp_path)?;
        let mut reader = response.body_mut().as_reader();
        let mut buffer = [0u8; 65536];

        loop {
            let bytes_read = reader.read(&mut buffer)?;
            if bytes_read == 0 {
                break;
            }
            file.write_all(&buffer[..bytes_read])?;
            if let Some(ref p) = pb {
                p.inc(bytes_read as u64);
            }
        }
        file.flush()
    })();

    // Never leave a truncated `.part` file behind on a failed transfer
    if let Err(e) = copied {
        let _ = fs::remove_file(&temp_path);
        if let Some(p) = pb {
            p.abandon();
        }
        return Err(e.into());
    }

    fs::rename(&temp_path, &target_path)?;

    if let Some(p) = pb {
        p.finish_and_clear();
        println!(
            "{} Saved to: {}",
            "✓".green().bold(),
            target_path.display().to_string().bold()
        );
    }

    Ok(target_path)
}

/// Where a material is stored: `<download_dir>/<course>/<category>`.
pub fn material_dir(material: &Material, config: &Config) -> PathBuf {
    let course_folder = if material.course_acronym.is_empty() {
        &material.course_name
    } else {
        &material.course_acronym
    };

    config
        .download_dir()
        .join(sanitize_filename(course_folder))
        .join(sanitize_filename(material.category.name()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::categorizer::Category;

    #[test]
    fn web_links_create_html_redirect_shortcuts_without_network() {
        let tmp = std::env::temp_dir().join(format!("gulms-test-weblinks-{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp);
        let config = Config::default();
        let mat = Material {
            name: "Computer Bus".to_string(),
            filename: "Computer Bus".to_string(),
            filesize: 0,
            fileurl: Some("https://www.geeksforgeeks.org/what-is-a-computer-bus/".to_string()),
            category: Category::WebLinks,
            sections: vec!["Unit 1".to_string()],
            timecreated: 0,
            timemodified: 0,
            course_name: "Computer Organization".to_string(),
            course_acronym: "COA".to_string(),
        };

        let path = download_material(&mat, &config, Some(&tmp), false, None).unwrap();
        assert!(path.is_file());
        assert_eq!(path.file_name().unwrap(), "Computer Bus.html");

        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("http-equiv=\"refresh\""));
        assert!(content.contains("https://www.geeksforgeeks.org/what-is-a-computer-bus/"));

        // Second call should return cached without error
        let cached_path = download_material(&mat, &config, Some(&tmp), false, None).unwrap();
        assert_eq!(path, cached_path);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn size_human_shows_link_for_web_links() {
        let mat = Material {
            name: "L1 Reading".to_string(),
            filename: "L1 Reading".to_string(),
            filesize: 0,
            fileurl: Some("https://example.com".to_string()),
            category: Category::WebLinks,
            sections: vec![],
            timecreated: 0,
            timemodified: 0,
            course_name: "".to_string(),
            course_acronym: "".to_string(),
        };
        assert!(mat.is_url());
        assert_eq!(mat.size_human(), "link");
    }
}
