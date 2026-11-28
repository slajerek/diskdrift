#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CloudFiles {
    #[default]
    Ask,
    Download,
    Skip,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureReason {
    InsufficientSpace,
    CloudSkipped,
    DownloadUnsupported,
    DownloadTimeout,
    Cancelled,
}

#[cfg(test)]
mod tests {
    use super::CloudFiles;

    #[test]
    fn cloud_files_defaults_to_ask() {
        assert_eq!(CloudFiles::default(), CloudFiles::Ask);
    }
}
