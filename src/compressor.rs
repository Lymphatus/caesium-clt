use crate::options::{MinSavingsThreshold, OutputFormat, OverwritePolicy};
use serde::Serialize;
// use crate::scan_files::get_file_mime_type;
use caesium::parameters::{CSParameters, ChromaSubsampling};
use caesium::{compress_in_memory, compress_to_size_in_memory, convert_in_memory, SupportedFileTypes};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use rayon::iter::ParallelIterator;
use rayon::prelude::IntoParallelRefIterator;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::ffi::OsString;
use std::fmt::Display;
use std::fs::{File, FileTimes, Metadata};
use std::io::{Read, Write};
#[cfg(target_os = "windows")]
use std::os::windows::fs::FileTimesExt;
use std::path::{absolute, Path, PathBuf};
use std::{fs, io};

#[derive(Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CompressionStatus {
    Success,
    Skipped,
    Error,
}

impl Display for CompressionStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompressionStatus::Success => write!(f, "Success"),
            CompressionStatus::Skipped => write!(f, "Skipped"),
            CompressionStatus::Error => write!(f, "Error"),
        }
    }
}
#[derive(Debug, Serialize)]
pub struct CompressionResult {
    pub original_path: String,
    pub output_path: String,
    pub original_size: u64,
    pub compressed_size: u64,
    pub status: CompressionStatus,
    pub message: String,
}

pub struct CompressionOptions {
    pub quality: Option<u32>,
    pub max_size: Option<usize>,
    pub lossless: bool,
    pub exif: bool,
    pub keep_orientation: bool,
    pub png_opt_level: u8,
    pub zopfli: bool,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub long_edge: Option<u32>,
    pub short_edge: Option<u32>,
    pub output_folder: Option<PathBuf>,
    pub same_folder_as_input: bool,
    pub base_path: PathBuf,
    pub suffix: Option<String>,
    pub overwrite_policy: OverwritePolicy,
    pub format: OutputFormat,
    pub keep_dates: bool,
    pub keep_structure: bool,
    pub jpeg_chroma_subsampling: ChromaSubsampling,
    pub jpeg_baseline: bool,
    pub no_upscale: bool,
    pub strip_icc: bool,
    pub min_savings: Option<MinSavingsThreshold>,
}

const MAX_FILE_SIZE: u64 = 500 * 1024 * 1024;

pub fn start_compression(
    input_files: &[PathBuf],
    options: &CompressionOptions,
    multi_progress: &MultiProgress,
    progress_bar: &ProgressBar,
    dry_run: bool,
) -> Vec<CompressionResult> {
    let jobs = plan_output_paths(input_files, options);
    progress_bar.set_length(jobs.len() as u64);
    jobs.par_iter()
        .map(|(index, output_path)| {
            let input_file = &input_files[*index];
            let spinner = multi_progress.add(ProgressBar::new_spinner());
            spinner.set_style(
                ProgressStyle::default_spinner()
                    .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"])
                    .template("{spinner:.cyan} {msg}")
                    .unwrap_or(ProgressStyle::default_spinner()),
            );
            spinner.set_message(format!("{}", input_file.display()));
            spinner.enable_steady_tick(std::time::Duration::from_millis(100));

            let result = perform_compression(input_file, output_path.as_deref(), options, dry_run);

            spinner.finish_and_clear();
            progress_bar.inc(1);
            result
        })
        .collect()
}

fn perform_compression(
    input_file: &PathBuf,
    output_path: Option<&Path>,
    options: &CompressionOptions,
    dry_run: bool,
) -> CompressionResult {
    let mut compression_result = CompressionResult {
        original_path: input_file.display().to_string(),
        output_path: String::new(),
        original_size: 0,
        compressed_size: 0,
        status: CompressionStatus::Error,
        message: String::new(),
    };

    let input_file_metadata = match input_file.metadata() {
        Ok(metadata) => metadata,
        Err(_) => {
            compression_result.message = "Error reading file metadata".to_string();
            return compression_result;
        }
    };

    let original_file_size = input_file_metadata.len();

    if original_file_size > MAX_FILE_SIZE {
        compression_result.message = "File exceeds 500Mb, skipping.".to_string();
        compression_result.status = CompressionStatus::Skipped;
        return compression_result;
    }

    compression_result.original_size = original_file_size;

    let Some(output_full_path) = output_path else {
        compression_result.message = "Error setting up output path".to_string();
        return compression_result;
    };
    if !dry_run {
        if let Some(parent) = output_full_path.parent() {
            if !parent.is_dir() && fs::create_dir_all(parent).is_err() {
                compression_result.message = "Error creating output directory".to_string();
                return compression_result;
            }
        }
    }
    compression_result.output_path = output_full_path.display().to_string();

    if skip_due_to_overwrite_policy(options, output_full_path, original_file_size, &mut compression_result) {
        return compression_result;
    }

    if dry_run {
        compression_result.status = CompressionStatus::Success;
        compression_result.compressed_size = original_file_size;
        return compression_result;
    }

    let compressed_image = match perform_image_compression(input_file, options, &mut compression_result) {
        Some(image) => image,
        None => return compression_result,
    };

    let output_file_size = compressed_image.len() as u64;

    if skip_due_to_insufficient_savings(
        options.min_savings,
        original_file_size,
        output_file_size,
        &mut compression_result,
    ) {
        return compression_result;
    }

    if skip_due_to_bigger_policy(
        options,
        output_full_path,
        output_file_size,
        original_file_size,
        &mut compression_result,
    ) {
        return compression_result;
    }

    let file = if options.overwrite_policy == OverwritePolicy::Never {
        File::create_new(output_full_path)
    } else {
        File::create(output_full_path)
    };
    let file = match file {
        Ok(file) => file,
        Err(err)
            if err.kind() == io::ErrorKind::AlreadyExists && options.overwrite_policy == OverwritePolicy::Never =>
        {
            mark_existing_output(&mut compression_result, original_file_size);
            return compression_result;
        }
        Err(_) => {
            compression_result.message = "Error creating output file".to_string();
            return compression_result;
        }
    };
    if let Err(msg) = write_compressed_file(file, &compressed_image, options, &input_file_metadata) {
        compression_result.message = msg;
        return compression_result;
    }

    compression_result.status = CompressionStatus::Success;
    compression_result.compressed_size = output_file_size;
    compression_result
}

fn is_resize_needed(options: &CompressionOptions) -> bool {
    options.width.is_some() || options.height.is_some() || options.long_edge.is_some() || options.short_edge.is_some()
}

fn output_path(input: &Path, options: &CompressionOptions) -> Option<PathBuf> {
    let directory = if options.same_folder_as_input {
        input.parent()?
    } else {
        options.output_folder.as_deref()?
    };
    let (directory, name) = compute_output_full_path(
        directory,
        input,
        &options.base_path,
        options.keep_structure,
        options.suffix.as_deref().unwrap_or(""),
        options.format,
        options.same_folder_as_input || directory == options.base_path,
    )?;
    Some(directory.join(name))
}

fn resolved_path(path: &Path) -> PathBuf {
    let absolute_path = absolute(path).unwrap_or_else(|_| path.to_owned());
    // Resolve directory aliases even when the output or its directory does not exist yet.
    let mut path = absolute_path.clone();
    for ancestor in absolute_path.ancestors() {
        if let Ok(mut resolved) = fs::canonicalize(ancestor) {
            for component in absolute_path.strip_prefix(ancestor).unwrap().components() {
                match component {
                    std::path::Component::ParentDir => {
                        resolved.pop();
                    }
                    _ => resolved.push(component),
                }
            }
            path = resolved;
            break;
        }
    }
    path
}

fn collision_key(path: PathBuf) -> PathBuf {
    // The usual Windows and macOS volumes are case-insensitive.
    if cfg!(any(windows, target_os = "macos")) {
        if let Some(text) = path.to_str() {
            let folded = text.to_lowercase();
            #[cfg(target_os = "macos")]
            let folded = {
                use unicode_normalization::UnicodeNormalization;
                folded.nfd().collect::<String>()
            };
            return PathBuf::from(folded);
        }
    }
    path
}

fn plan_output_paths(inputs: &[PathBuf], options: &CompressionOptions) -> Vec<(usize, Option<PathBuf>)> {
    let mut paths: Vec<_> = inputs.iter().map(|input| output_path(input, options)).collect();
    let sources: Vec<_> = inputs.iter().map(|p| resolved_path(p)).collect();
    let destinations: Vec<_> = paths.iter().map(|p| p.as_deref().map(resolved_path)).collect();
    let mut order: Vec<_> = (0..inputs.len()).collect();
    order.sort_by(|&a, &b| sources[a].cmp(&sources[b]).then_with(|| inputs[a].cmp(&inputs[b])));

    // Overlapping arguments can request the same conversion twice. Keep distinct destinations,
    // including an alias with a different output filename.
    let mut unique = HashSet::new();
    order.retain(|&i| unique.insert((&sources[i], &destinations[i])));
    let source_keys: Vec<_> = sources.into_iter().map(collision_key).collect();
    let destinations: Vec<_> = destinations.into_iter().map(|p| p.map(collision_key)).collect();
    let mut readers = HashMap::new();
    for &i in &order {
        *readers.entry(&source_keys[i]).or_insert(0usize) += 1;
    }

    // Reserve every natural name before allocating any numbered names.
    let mut reserved = HashSet::new();
    let mut collisions = Vec::new();
    for &i in &order {
        if let Some(key) = &destinations[i] {
            // Only a sole reader can safely modify its source in place.
            let writable = match readers.get(key) {
                None => true,
                Some(1) => key == &source_keys[i],
                Some(_) => false,
            };
            if !writable || !reserved.insert(key.clone()) {
                collisions.push((i, key));
            }
        }
    }

    reserved.extend(source_keys.iter().cloned());
    let mut suffixes = HashMap::new();
    for (index, key) in collisions {
        let path = paths[index].as_mut().unwrap();
        let next = suffixes.entry(key).or_insert(1usize);
        loop {
            let mut name = path.file_stem().unwrap_or_default().to_os_string();
            name.push(format!(" ({next})"));
            if let Some(extension) = path.extension() {
                name.push(".");
                name.push(extension);
            }
            *next += 1;
            let candidate = path.with_file_name(name);
            let candidate_key = collision_key(resolved_path(&candidate));
            if reserved.insert(candidate_key) {
                *path = candidate;
                break;
            }
        }
    }
    // Report results in the original argument order.
    order.sort_unstable();
    order.into_iter().map(|i| (i, paths[i].take())).collect()
}

fn mark_existing_output(result: &mut CompressionResult, original_size: u64) {
    result.status = CompressionStatus::Skipped;
    result.compressed_size = original_size;
    result.message = "File already exists, skipped due overwrite policy".to_string();
}

fn skip_due_to_overwrite_policy(
    options: &CompressionOptions,
    output_path: &Path,
    original_size: u64,
    compression_result: &mut CompressionResult,
) -> bool {
    if options.overwrite_policy == OverwritePolicy::Never && output_path.exists() {
        mark_existing_output(compression_result, original_size);
        return true;
    }

    false
}

fn get_file_mime_type_from_buffer(buffer: &[u8]) -> Option<String> {
    match infer::get(buffer) {
        Some(v) => Option::from(v.mime_type().to_string()),
        None => None,
    }
}

fn perform_image_compression(
    input_file: &PathBuf,
    options: &CompressionOptions,
    compression_result: &mut CompressionResult,
) -> Option<Vec<u8>> {
    let input_file_buffer = match read_file_to_vec(input_file) {
        Ok(b) => b,
        Err(_) => {
            compression_result.message = "Error reading input file".to_string();
            return None;
        }
    };

    let mut compression_parameters = match build_compression_parameters(options, &input_file_buffer) {
        Ok(p) => p,
        Err(e) => {
            compression_result.message = format!("Error building compression parameters: {e}");
            return None;
        }
    };

    let compression_result_data = match (options.max_size, options.format) {
        (Some(max_size), format) if format != OutputFormat::Original => {
            let converted_image = convert_in_memory(
                input_file_buffer,
                &compression_parameters,
                map_supported_formats(format),
            )
            .ok()?;
            compress_to_size_in_memory(converted_image, &mut compression_parameters, max_size, true)
        }
        (Some(max_size), _) => {
            compress_to_size_in_memory(input_file_buffer, &mut compression_parameters, max_size, true)
        }
        (None, format) if format != OutputFormat::Original => convert_in_memory(
            input_file_buffer,
            &compression_parameters,
            map_supported_formats(format),
        ),
        _ => compress_in_memory(input_file_buffer, &compression_parameters),
    };

    match compression_result_data {
        Ok(compressed_image) => Some(compressed_image),
        Err(e) => {
            compression_result.message = format!("Error compressing file: {e}");
            None
        }
    }
}

fn skip_due_to_insufficient_savings(
    min_savings: Option<MinSavingsThreshold>,
    original_size: u64,
    compressed_size: u64,
    compression_result: &mut CompressionResult,
) -> bool {
    let Some(threshold) = min_savings else {
        return false;
    };

    if original_size == 0 {
        return false;
    }

    let actual_savings = original_size.saturating_sub(compressed_size);

    match threshold {
        MinSavingsThreshold::Percentage(percent) => {
            let savings_percent = (actual_savings as f64 / original_size as f64) * 100.0;

            if savings_percent < percent {
                compression_result.status = CompressionStatus::Skipped;
                compression_result.compressed_size = original_size;
                compression_result.message =
                    format!("Insufficient savings: {savings_percent:.2}% < {percent:.2}%, skipped",);
                true
            } else {
                false
            }
        }
        MinSavingsThreshold::Bytes(min_bytes) => {
            if actual_savings < min_bytes {
                compression_result.status = CompressionStatus::Skipped;
                compression_result.compressed_size = original_size;
                compression_result.message = format!(
                    "Insufficient savings: {} < {}, skipped",
                    bytesize::ByteSize::b(actual_savings),
                    bytesize::ByteSize::b(min_bytes)
                );
                true
            } else {
                false
            }
        }
    }
}

fn skip_due_to_bigger_policy(
    options: &CompressionOptions,
    output_path: &Path,
    output_size: u64,
    original_size: u64,
    compression_result: &mut CompressionResult,
) -> bool {
    if output_path.exists() && options.overwrite_policy == OverwritePolicy::Bigger {
        match output_path.metadata() {
            Ok(existing_metadata) => {
                if existing_metadata.len() <= output_size {
                    compression_result.status = CompressionStatus::Skipped;
                    compression_result.compressed_size = original_size;
                    compression_result.message = "File already exists, skipped due overwrite policy".to_string();
                    return true;
                }
            }
            Err(_) => {
                compression_result.message = "Error reading existing file metadata".to_string();
                return false;
            }
        }
    }

    false
}

fn write_compressed_file(
    mut output_file: File,
    compressed_image: &[u8],
    options: &CompressionOptions,
    input_file_metadata: &Metadata,
) -> Result<(), String> {
    output_file
        .write_all(compressed_image)
        .map_err(|_| "Error writing output file".to_string())?;

    if options.keep_dates {
        preserve_file_times(&output_file, input_file_metadata)
            .map_err(|_| "Error preserving file times".to_string())?;
    }

    Ok(())
}

fn build_compression_parameters(options: &CompressionOptions, buffer: &[u8]) -> Result<CSParameters, Box<dyn Error>> {
    let mut parameters = CSParameters::new();
    let quality = options.quality.unwrap_or(80);

    parameters.jpeg.quality = quality;
    parameters.png.quality = quality;
    parameters.webp.quality = quality;
    parameters.gif.quality = if options.lossless {
        100
    } else if quality == 0 {
        1
    } else {
        quality
    };
    parameters.jpeg.preserve_icc = !options.strip_icc;

    parameters.jpeg.optimize = options.lossless;
    parameters.png.optimize = options.lossless;
    parameters.webp.lossless = options.lossless;

    parameters.keep_metadata = options.exif;
    parameters.keep_rotation = options.keep_orientation;

    parameters.jpeg.chroma_subsampling = options.jpeg_chroma_subsampling;
    parameters.jpeg.progressive = !options.jpeg_baseline;

    parameters.png.optimization_level = options.png_opt_level;
    parameters.png.force_zopfli = options.zopfli;

    let needs_resize = is_resize_needed(options);
    if needs_resize {
        let mime_type = get_file_mime_type_from_buffer(buffer);
        build_resize_parameters(options, &mut parameters, buffer, mime_type)?;
    }

    Ok(parameters)
}

fn compute_output_full_path(
    output_directory: &Path,
    input_file_path: &Path,
    base_directory: &PathBuf,
    keep_structure: bool,
    suffix: &str,
    format: OutputFormat,
    same_folder_as_input: bool,
) -> Option<(PathBuf, OsString)> {
    let extension = match format {
        OutputFormat::Jpeg => "jpg".into(),
        OutputFormat::Png => "png".into(),
        OutputFormat::Webp => "webp".into(),
        OutputFormat::Tiff => "tiff".into(),
        OutputFormat::Gif => "gif".into(),
        OutputFormat::Original => input_file_path.extension().unwrap_or_default().to_os_string(),
    };

    let base_name = input_file_path.file_stem().unwrap_or_default().to_os_string();
    let mut output_file_name = base_name;
    output_file_name.push(suffix);
    if !extension.is_empty() {
        output_file_name.push(".");
        output_file_name.push(extension);
    }

    if keep_structure {
        let parent = input_file_path.parent()?;
        if !parent.exists() {
            return None;
        }
        let parent = match absolute(parent) {
            Ok(p) => p,
            Err(_) => return None,
        };

        if same_folder_as_input {
            return Some((parent.clone(), output_file_name));
        }
        let output_path_prefix = if !base_directory.clone().into_os_string().is_empty() {
            match parent.strip_prefix(base_directory) {
                Ok(p) => p.to_path_buf(),
                Err(_) => return None,
            }
        } else {
            let prefix = parent.display().to_string().replace(":", "");
            PathBuf::from(prefix)
        };
        let full_output_directory = output_directory.join(output_path_prefix);
        Some((full_output_directory, output_file_name))
    } else {
        Some((PathBuf::from(output_directory), output_file_name))
    }
}

fn build_resize_parameters(
    options: &CompressionOptions,
    parameters: &mut CSParameters,
    buffer: &[u8],
    mime_type: Option<String>,
) -> Result<(), Box<dyn Error>> {
    let (width, height) = get_real_resolution(buffer, mime_type, options.exif || options.keep_orientation)?;

    if options.width.is_some() || options.height.is_some() {
        parameters.width = options.width.unwrap_or(0);
        parameters.height = options.height.unwrap_or(0);
    } else if options.long_edge.is_some() {
        let long_edge = options.long_edge.unwrap_or(0);
        if width > height {
            parameters.width = long_edge;
        } else {
            parameters.height = long_edge;
        }
    } else if options.short_edge.is_some() {
        let short_edge = options.short_edge.unwrap_or(0);
        if width < height {
            parameters.width = short_edge;
        } else {
            parameters.height = short_edge;
        }
    }

    if options.no_upscale && (parameters.width >= width as u32 || parameters.height >= height as u32) {
        parameters.width = 0;
        parameters.height = 0;
    }

    Ok(())
}

fn get_real_resolution(
    buffer: &[u8],
    mime_type: Option<String>,
    keep_metadata: bool,
) -> Result<(usize, usize), Box<dyn Error>> {
    let resolution = imagesize::blob_size(buffer)?;
    let mut orientation = 1;
    let mime = mime_type.unwrap_or("".to_string());
    if mime == "image/jpeg" && keep_metadata {
        if let Ok(e) = exif::Reader::new().read_from_container(&mut std::io::Cursor::new(buffer)) {
            let exif_field = match e.get_field(exif::Tag::Orientation, exif::In::PRIMARY) {
                Some(f) => f,
                None => return Ok((resolution.width, resolution.height)),
            };
            orientation = exif_field.value.get_uint(0).unwrap_or(1);
        };
    }
    let (width, height) = match orientation {
        5..=8 => (resolution.height, resolution.width),
        _ => (resolution.width, resolution.height),
    };

    Ok((width, height))
}

fn preserve_file_times(output_file: &File, original_file_metadata: &Metadata) -> io::Result<()> {
    let (last_modification_time, last_access_time) =
        (original_file_metadata.modified()?, original_file_metadata.accessed()?);
    #[cfg(target_os = "windows")]
    {
        let creation_time = original_file_metadata.created()?;

        output_file.set_times(
            FileTimes::new()
                .set_modified(last_modification_time)
                .set_accessed(last_access_time)
                .set_created(creation_time),
        )?;
    }

    #[cfg(not(target_os = "windows"))]
    {
        output_file.set_times(
            FileTimes::new()
                .set_modified(last_modification_time)
                .set_accessed(last_access_time),
        )?;
    }

    Ok(())
}
fn map_supported_formats(format: OutputFormat) -> SupportedFileTypes {
    match format {
        OutputFormat::Jpeg => SupportedFileTypes::Jpeg,
        OutputFormat::Png => SupportedFileTypes::Png,
        OutputFormat::Gif => SupportedFileTypes::Gif,
        OutputFormat::Webp => SupportedFileTypes::WebP,
        OutputFormat::Tiff => SupportedFileTypes::Tiff,
        _ => SupportedFileTypes::Unkn,
    }
}

fn read_file_to_vec(file_path: &PathBuf) -> io::Result<Vec<u8>> {
    let mut file = File::open(file_path)?;
    let mut buffer = Vec::new();
    file.read_to_end(&mut buffer)?;
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use indicatif::ProgressDrawTarget;
    use std::time::UNIX_EPOCH;
    use tempfile::tempdir;

    #[test]
    fn test_compute_output_full_path() {
        // Create temporary directories for testing
        let temp_dir = tempdir().unwrap();
        let output_directory = temp_dir.path().join("output");
        let base_directory = temp_dir.path().join("base");
        let input_folder = base_directory.join("folder");

        // Create the necessary directory structure
        fs::create_dir_all(&output_directory).unwrap();
        fs::create_dir_all(&input_folder).unwrap();

        // Test case 1: keep_structure = true
        let input_file_path = input_folder.join("test.jpg");
        let result = compute_output_full_path(
            &output_directory,
            &input_file_path,
            &base_directory,
            true,
            "_suffix",
            OutputFormat::Original,
            false,
        )
        .unwrap();
        assert_eq!(result, (output_directory.join("folder"), "test_suffix.jpg".into()));

        // Test case 2: keep_structure = false
        let result = compute_output_full_path(
            &output_directory,
            &input_file_path,
            &base_directory,
            false,
            "_suffix",
            OutputFormat::Original,
            false,
        )
        .unwrap();
        assert_eq!(result, (output_directory.clone(), "test_suffix.jpg".into()));

        // Test case 3: input file without extension
        let input_file_path = input_folder.join("test");
        let result = compute_output_full_path(
            &output_directory,
            &input_file_path,
            &base_directory,
            false,
            "_suffix",
            OutputFormat::Original,
            false,
        )
        .unwrap();
        assert_eq!(result, (output_directory.clone(), "test_suffix".into()));

        // Test case 4: input file with different base directory
        let different_base = temp_dir.path().join("different_base");
        let different_folder = different_base.join("folder");
        fs::create_dir_all(&different_folder).unwrap();
        let input_file_path = different_folder.join("test.jpg");
        let result = compute_output_full_path(
            &output_directory,
            &input_file_path,
            &base_directory,
            false,
            "_suffix",
            OutputFormat::Original,
            false,
        )
        .unwrap();
        assert_eq!(result, (output_directory.clone(), "test_suffix.jpg".into()));

        // Test case 5: input file with OutputFormat::Jpeg
        let result = compute_output_full_path(
            &output_directory,
            &input_file_path,
            &base_directory,
            false,
            "_suffix",
            OutputFormat::Jpeg,
            false,
        )
        .unwrap();
        assert_eq!(result, (output_directory.clone(), "test_suffix.jpg".into()));

        // Test case 6: input file with OutputFormat::Png
        let result = compute_output_full_path(
            &output_directory,
            &input_file_path,
            &base_directory,
            false,
            "_suffix",
            OutputFormat::Png,
            false,
        )
        .unwrap();
        assert_eq!(result, (output_directory.clone(), "test_suffix.png".into()));

        // Test case 7: input file with OutputFormat::Webp
        let result = compute_output_full_path(
            &output_directory,
            &input_file_path,
            &base_directory,
            false,
            "_suffix",
            OutputFormat::Webp,
            false,
        )
        .unwrap();
        assert_eq!(result, (output_directory.clone(), "test_suffix.webp".into()));

        // Test case 8: input file with OutputFormat::Tiff
        let result = compute_output_full_path(
            &output_directory,
            &input_file_path,
            &base_directory,
            false,
            "_suffix",
            OutputFormat::Tiff,
            false,
        )
        .unwrap();

        assert_eq!(result, (output_directory.clone(), "test_suffix.tiff".into()));

        // Test case 8: input file with OutputFormat::Gif
        let result = compute_output_full_path(
            &output_directory,
            &input_file_path,
            &base_directory,
            false,
            "_suffix",
            OutputFormat::Gif,
            false,
        )
        .unwrap();

        assert_eq!(result, (output_directory.clone(), "test_suffix.gif".into()));

        // Test case 10: same_folder_as_input with subfolder
        let subfolder = input_folder.join("subfolder");
        fs::create_dir_all(&subfolder).unwrap();
        let input_file_path = subfolder.join("test.jpg");
        let result = compute_output_full_path(
            &output_directory,
            &input_file_path,
            &base_directory,
            true,
            "_suffix",
            OutputFormat::Original,
            true,
        )
        .unwrap();
        assert_eq!(result, (subfolder, "test_suffix.jpg".into()));
    }

    #[test]
    fn conversion_assigns_repeatable_names_before_writing() {
        let directory = tempdir().unwrap();
        let paths: Vec<_> = ["photo.png", "photo (1).png", "photo.jpg"]
            .iter()
            .map(|name| directory.path().join(name))
            .collect();
        fs::copy("samples/p0.png", &paths[0]).unwrap();
        fs::copy("samples/p0.png", &paths[1]).unwrap();
        fs::copy("samples/j0.JPG", &paths[2]).unwrap();
        let out = directory.path().join("out");
        let mut options = setup_options();
        options.output_folder = Some(out.clone());
        options.base_path = directory.path().into();
        options.format = OutputFormat::Webp;
        options.overwrite_policy = OverwritePolicy::Never;
        let progress = MultiProgress::with_draw_target(ProgressDrawTarget::hidden());
        let bar = ProgressBar::hidden();
        let expected = ["photo (2).webp", "photo (1).webp", "photo.webp"];

        let preview = start_compression(&paths, &options, &progress, &bar, true);
        assert!(!out.exists());
        for (result, name) in preview.iter().zip(expected) {
            assert_eq!(Path::new(&result.output_path), out.join(name));
        }
        let mut reversed = paths.clone();
        reversed.reverse();
        reversed.push(reversed[0].clone());
        let actual = start_compression(&reversed, &options, &progress, &bar, false);
        assert_eq!(actual.len(), preview.len());
        for (result, planned) in actual.iter().rev().zip(&preview) {
            assert!(matches!(result.status, CompressionStatus::Success));
            assert_eq!(result.output_path, planned.output_path);
            assert!(Path::new(&result.output_path).is_file());
        }
        let repeated = start_compression(&paths, &options, &progress, &bar, false);
        assert!(repeated.iter().all(|r| matches!(r.status, CompressionStatus::Skipped)));
        assert_eq!(fs::read_dir(out).unwrap().count(), 3);
    }

    #[test]
    fn converting_beside_an_input_preserves_its_natural_name() {
        let directory = tempdir().unwrap();
        let inputs = [directory.path().join("photo.jpg"), directory.path().join("photo.webp")];
        let mut options = setup_options();
        options.same_folder_as_input = true;
        options.format = OutputFormat::Webp;
        assert_eq!(
            plan_output_paths(&inputs, &options),
            [
                (0, Some(directory.path().join("photo (1).webp"))),
                (1, Some(inputs[1].clone()))
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_source_with_two_names_is_not_modified_while_another_job_reads_it() {
        let directory = tempdir().unwrap();
        let photo = directory.path().join("photo.webp");
        let alias = directory.path().join("alias.jpg");
        fs::copy("samples/w0.webp", &photo).unwrap();
        std::os::unix::fs::symlink(&photo, &alias).unwrap();
        let mut options = setup_options();
        options.same_folder_as_input = true;
        options.format = OutputFormat::Webp;
        assert_eq!(
            plan_output_paths(&[photo, alias], &options),
            [
                (0, Some(directory.path().join("photo (1).webp"))),
                (1, Some(directory.path().join("alias.webp")))
            ]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn equivalent_unicode_spellings_reserve_the_same_output_name() {
        assert_eq!(
            collision_key(PathBuf::from("Café.webp")),
            collision_key(PathBuf::from("Cafe\u{301}.webp"))
        );
    }

    #[test]
    fn output_directory_alias_cannot_steal_an_inputs_name() {
        let directory = tempdir().unwrap();
        let sub = directory.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let inputs = [directory.path().join("photo.jpg"), directory.path().join("photo.webp")];
        for file in &inputs {
            File::create(file).unwrap();
        }
        let mut options = setup_options();
        options.output_folder = Some(sub.join(".."));
        options.format = OutputFormat::Webp;
        let paths = plan_output_paths(&inputs, &options);
        assert_eq!(paths[0].1.as_ref().unwrap().file_name().unwrap(), "photo (1).webp");
        assert_eq!(paths[1].1.as_ref().unwrap().file_name().unwrap(), "photo.webp");
    }

    #[test]
    fn test_perform_compression() {
        let input_files = vec![
            absolute(PathBuf::from("samples/j0.JPG")).unwrap(),
            absolute(PathBuf::from("samples/p0.png")).unwrap(),
            absolute(PathBuf::from("samples/w0.webp")).unwrap(),
            absolute(PathBuf::from("samples/t0.tif")).unwrap(),
        ];

        let mut options = setup_options();
        options.base_path = absolute(PathBuf::from("samples")).unwrap();
        let multi_progress = indicatif::MultiProgress::new();
        multi_progress.set_draw_target(ProgressDrawTarget::hidden());
        let progress_bar = multi_progress.add(ProgressBar::new(input_files.len() as u64));
        let temp_dir = tempdir().unwrap().path().to_path_buf();
        options.output_folder = Some(temp_dir.clone());

        let mut results = start_compression(&input_files, &options, &multi_progress, &progress_bar, false);
        assert_eq!(results.len(), 4);
        assert!(results.iter().all(|r| matches!(r.status, CompressionStatus::Success)));
        assert!(results.iter().all(|r| fs::exists(&r.output_path).unwrap_or(false)));
        assert_eq!(PathBuf::from(&results[0].output_path), temp_dir.join("j0.JPG"));
        assert_eq!(PathBuf::from(&results[1].output_path), temp_dir.join("p0.png"));
        assert_eq!(PathBuf::from(&results[2].output_path), temp_dir.join("w0.webp"));
        assert_eq!(PathBuf::from(&results[3].output_path), temp_dir.join("t0.tif"));

        let input_files = vec![
            absolute(PathBuf::from("samples/j0.JPG")).unwrap(),
            absolute(PathBuf::from("samples/p0.png")).unwrap(),
            absolute(PathBuf::from("samples/w0.webp")).unwrap(),
            absolute(PathBuf::from("samples/t0.tif")).unwrap(),
            absolute(PathBuf::from("samples/level_1_0/level_2_0/p2.png")).unwrap(),
            absolute(PathBuf::from("samples/level_1_0/level_2_0/level_3_0/g1.gif")).unwrap(),
            absolute(PathBuf::from("samples/level_1_0/j1.jpg")).unwrap(),
            absolute(PathBuf::from("samples/level_1_1/w1.webp")).unwrap(),
        ];

        let temp_dir = tempdir().unwrap().path().to_path_buf();
        options.output_folder = Some(temp_dir.clone());
        options.keep_structure = true;
        results = start_compression(&input_files, &options, &multi_progress, &progress_bar, false);
        assert_eq!(results.len(), 8);
        assert!(results.iter().all(|r| matches!(r.status, CompressionStatus::Success)));
        assert!(results.iter().all(|r| fs::exists(&r.output_path).unwrap_or(false)));
        assert_eq!(PathBuf::from(&results[0].output_path), temp_dir.join("j0.JPG"));
        assert_eq!(PathBuf::from(&results[1].output_path), temp_dir.join("p0.png"));
        assert_eq!(PathBuf::from(&results[2].output_path), temp_dir.join("w0.webp"));
        assert_eq!(PathBuf::from(&results[3].output_path), temp_dir.join("t0.tif"));
        assert_eq!(
            PathBuf::from(&results[4].output_path),
            temp_dir.join("level_1_0/level_2_0/p2.png")
        );
        assert_eq!(
            PathBuf::from(&results[5].output_path),
            temp_dir.join("level_1_0/level_2_0/level_3_0/g1.gif")
        );
        assert_eq!(
            PathBuf::from(&results[6].output_path),
            temp_dir.join("level_1_0/j1.jpg")
        );
        assert_eq!(
            PathBuf::from(&results[7].output_path),
            temp_dir.join("level_1_1/w1.webp")
        );

        options.quality = Some(100);

        options.overwrite_policy = OverwritePolicy::Never;
        results = start_compression(&input_files, &options, &multi_progress, &progress_bar, false);
        assert!(results.iter().all(|r| matches!(r.status, CompressionStatus::Skipped)));
        assert!(results.iter().all(|r| fs::exists(&r.output_path).unwrap_or(false)));

        options.quality = Some(100);
        options.overwrite_policy = OverwritePolicy::Bigger;
        results = start_compression(&input_files, &options, &multi_progress, &progress_bar, false);
        assert!(results.iter().all(|r| matches!(r.status, CompressionStatus::Skipped)));
        assert!(results.iter().all(|r| fs::exists(&r.output_path).unwrap_or(false)));

        options.quality = Some(100);
        options.overwrite_policy = OverwritePolicy::All;
        results = start_compression(&input_files, &options, &multi_progress, &progress_bar, true);
        assert!(results.iter().all(|r| matches!(r.status, CompressionStatus::Success)));
        assert!(results.iter().all(|r| fs::exists(&r.output_path).unwrap_or(false)));

        options.quality = Some(100);
        options.png_opt_level = 6;
        options.lossless = true;
        options.overwrite_policy = OverwritePolicy::All;
        results = start_compression(&input_files, &options, &multi_progress, &progress_bar, true);
        assert!(results.iter().all(|r| matches!(r.status, CompressionStatus::Success)));
        assert!(results.iter().all(|r| fs::exists(&r.output_path).unwrap_or(false)));

        options.quality = Some(80);
        options.keep_dates = true;
        results = start_compression(&input_files, &options, &multi_progress, &progress_bar, false);

        assert!(results.iter().all(|r| matches!(r.status, CompressionStatus::Success)));
        assert!(results.iter().all(|r| {
            let original_metadata = fs::metadata(&r.original_path).unwrap();
            let o_mtime = original_metadata
                .modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let o_ltime = original_metadata
                .accessed()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs();

            let compressed_metadata = fs::metadata(&r.output_path).unwrap();
            let c_mtime = compressed_metadata
                .modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let c_ltime = compressed_metadata
                .accessed()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs();
            o_mtime == c_mtime && (o_ltime + 10) >= c_ltime
        }));
        assert!(results.iter().all(|r| fs::exists(&r.output_path).unwrap_or(false)));
    }

    #[test]
    fn test_no_upscale_prevents_resize() {
        // Use an existing sample image and determine its real resolution
        let input_path = absolute(PathBuf::from("samples/p0.png")).unwrap();
        let buffer = std::fs::read(&input_path).unwrap();
        let (w, h) = get_real_resolution(&buffer, get_file_mime_type_from_buffer(&buffer), true).unwrap();

        let mut options = setup_options();
        options.no_upscale = true;
        options.width = Some((w + 100) as u32);
        let params = build_compression_parameters(&options, &buffer).unwrap();
        assert_eq!(params.width, 0);
        assert_eq!(params.height, 0);

        let mut options = setup_options();
        options.no_upscale = true;
        options.height = Some((h + 100) as u32);
        let params = build_compression_parameters(&options, &buffer).unwrap();
        assert_eq!(params.width, 0);
        assert_eq!(params.height, 0);

        let mut options = setup_options();
        options.no_upscale = true;
        options.long_edge = Some((w.max(h) + 100) as u32);
        let params = build_compression_parameters(&options, &buffer).unwrap();
        assert_eq!(params.width, 0);
        assert_eq!(params.height, 0);

        let mut options = setup_options();
        options.no_upscale = true;
        options.short_edge = Some((w.min(h) + 100) as u32);
        let params = build_compression_parameters(&options, &buffer).unwrap();
        assert_eq!(params.width, 0);
        assert_eq!(params.height, 0);
    }

    #[test]
    fn test_build_resize_parameters() {
        let input_path = absolute(PathBuf::from("samples/j0.JPG")).unwrap();
        let buffer = std::fs::read(&input_path).unwrap();
        let mime_type = get_file_mime_type_from_buffer(&buffer);

        let mut options = setup_options();
        options.width = Some(100);
        options.height = Some(100);
        let mut params = CSParameters::new();
        build_resize_parameters(&options, &mut params, &buffer, mime_type.clone()).unwrap();
        assert_eq!(params.width, 100);
        assert_eq!(params.height, 100);

        let mut options = setup_options();
        options.width = Some(100);
        let mut params = CSParameters::new();
        build_resize_parameters(&options, &mut params, &buffer, mime_type.clone()).unwrap();
        assert_eq!(params.width, 100);
        assert_eq!(params.height, 0);

        let mut options = setup_options();
        options.height = Some(100);
        let mut params = CSParameters::new();
        build_resize_parameters(&options, &mut params, &buffer, mime_type.clone()).unwrap();
        assert_eq!(params.width, 0);
        assert_eq!(params.height, 100);

        let mut options = setup_options();
        options.long_edge = Some(100);
        let mut params = CSParameters::new();
        build_resize_parameters(&options, &mut params, &buffer, mime_type.clone()).unwrap();
        assert_eq!(params.width, 0);
        assert_eq!(params.height, 100);

        let mut options = setup_options();
        options.short_edge = Some(50);
        let mut params = CSParameters::new();
        build_resize_parameters(&options, &mut params, &buffer, mime_type.clone()).unwrap();
        assert_eq!(params.width, 50);
        assert_eq!(params.height, 0);

        let mut options = setup_options();
        options.no_upscale = true;
        options.width = Some(20000);
        let mut params = CSParameters::new();
        build_resize_parameters(&options, &mut params, &buffer, mime_type.clone()).unwrap();
        assert_eq!(params.width, 0);
        assert_eq!(params.height, 0);
    }

    #[test]
    fn test_gif_quality_lossless_and_zero() {
        let input_path = absolute(PathBuf::from("samples/level_1_0/level_2_0/level_3_0/g1.gif")).unwrap();
        let buffer = std::fs::read(&input_path).unwrap();

        // Test case 1: lossless = true should set gif.quality to 100
        let mut options = setup_options();
        options.lossless = true;
        options.quality = Some(80);
        let params = build_compression_parameters(&options, &buffer).unwrap();
        assert_eq!(params.gif.quality, 100);

        // Test case 2: quality = 0 should set gif.quality to 1
        let mut options = setup_options();
        options.lossless = false;
        options.quality = Some(0);
        let params = build_compression_parameters(&options, &buffer).unwrap();
        assert_eq!(params.gif.quality, 1);

        // Test case 3: normal quality should pass through unchanged
        let mut options = setup_options();
        options.lossless = false;
        options.quality = Some(75);
        let params = build_compression_parameters(&options, &buffer).unwrap();
        assert_eq!(params.gif.quality, 75);
    }

    #[test]
    fn test_keep_orientation_parameters() {
        let input_path = absolute(PathBuf::from("samples/level_1_0/j1.jpg")).unwrap();
        let buffer = std::fs::read(&input_path).unwrap();

        // keep_orientation is passed through independently of exif
        for (exif, keep_orientation) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut options = setup_options();
            options.exif = exif;
            options.keep_orientation = keep_orientation;
            let params = build_compression_parameters(&options, &buffer).unwrap();
            assert_eq!(params.keep_metadata, exif);
            assert_eq!(params.keep_rotation, keep_orientation);
        }
    }

    #[test]
    fn test_min_savings_skips_files() {
        let input_files = vec![absolute(PathBuf::from("samples/j0.JPG")).unwrap()];

        let multi_progress = indicatif::MultiProgress::new();
        multi_progress.set_draw_target(ProgressDrawTarget::hidden());
        let progress_bar = multi_progress.add(ProgressBar::new(input_files.len() as u64));

        // Test with very high percentage threshold - should skip files
        let temp_dir = tempdir().unwrap().path().to_path_buf();
        let mut options = setup_options();
        options.base_path = absolute(PathBuf::from("samples")).unwrap();
        options.output_folder = Some(temp_dir.clone());
        options.quality = Some(95); // High quality = small savings
        options.min_savings = Some(MinSavingsThreshold::Percentage(99.0)); // Require 99% savings (unrealistic)

        let results = start_compression(&input_files, &options, &multi_progress, &progress_bar, false);
        assert!(results.iter().all(|r| matches!(r.status, CompressionStatus::Skipped)));
        assert!(results.iter().all(|r| r.message.contains("Insufficient savings")));
        // Files should NOT be written when skipped
        assert!(results.iter().all(|r| !fs::exists(&r.output_path).unwrap_or(true)));

        // Test with very high byte threshold - should skip files
        let temp_dir2 = tempdir().unwrap().path().to_path_buf();
        let mut options2 = setup_options();
        options2.base_path = absolute(PathBuf::from("samples")).unwrap();
        options2.output_folder = Some(temp_dir2.clone());
        options2.quality = Some(95);
        options2.min_savings = Some(MinSavingsThreshold::Bytes(100_000_000)); // Require 100MB savings (unrealistic)

        let results2 = start_compression(&input_files, &options2, &multi_progress, &progress_bar, false);
        assert!(results2.iter().all(|r| matches!(r.status, CompressionStatus::Skipped)));
        assert!(results2.iter().all(|r| r.message.contains("Insufficient savings")));

        // Test with low threshold - should succeed
        let temp_dir3 = tempdir().unwrap().path().to_path_buf();
        let mut options3 = setup_options();
        options3.base_path = absolute(PathBuf::from("samples")).unwrap();
        options3.output_folder = Some(temp_dir3.clone());
        options3.quality = Some(50); // Lower quality = more savings
        options3.min_savings = Some(MinSavingsThreshold::Percentage(0.1)); // Very low threshold

        let results3 = start_compression(&input_files, &options3, &multi_progress, &progress_bar, false);
        assert!(results3.iter().all(|r| matches!(r.status, CompressionStatus::Success)));
        assert!(results3.iter().all(|r| fs::exists(&r.output_path).unwrap_or(false)));

        // Test with decimal percentage threshold
        let temp_dir4 = tempdir().unwrap().path().to_path_buf();
        let mut options4 = setup_options();
        options4.base_path = absolute(PathBuf::from("samples")).unwrap();
        options4.output_folder = Some(temp_dir4.clone());
        options4.quality = Some(95);
        options4.min_savings = Some(MinSavingsThreshold::Percentage(50.5)); // 50.5% threshold

        let results4 = start_compression(&input_files, &options4, &multi_progress, &progress_bar, false);
        // With high quality (95), savings should be less than 50.5%, so files should be skipped
        assert!(results4.iter().all(|r| matches!(r.status, CompressionStatus::Skipped)));

        // Test with no min_savings - should always succeed
        let temp_dir5 = tempdir().unwrap().path().to_path_buf();
        let mut options5 = setup_options();
        options5.base_path = absolute(PathBuf::from("samples")).unwrap();
        options5.output_folder = Some(temp_dir5.clone());
        options5.quality = Some(95);
        options5.min_savings = None;

        let results5 = start_compression(&input_files, &options5, &multi_progress, &progress_bar, false);
        assert!(results5.iter().all(|r| matches!(r.status, CompressionStatus::Success)));
    }

    fn setup_options() -> CompressionOptions {
        CompressionOptions {
            quality: Some(80),
            lossless: false,
            output_folder: None,
            same_folder_as_input: false,
            overwrite_policy: OverwritePolicy::All,
            format: OutputFormat::Original,
            suffix: None,
            keep_structure: false,
            width: None,
            height: None,
            long_edge: None,
            short_edge: None,
            max_size: None,
            keep_dates: false,
            exif: true,
            keep_orientation: false,
            png_opt_level: 0,
            jpeg_chroma_subsampling: ChromaSubsampling::Auto,
            jpeg_baseline: false,
            zopfli: false,
            base_path: PathBuf::new(),
            no_upscale: false,
            strip_icc: false,
            min_savings: None,
        }
    }
}
