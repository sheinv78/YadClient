use crate::Result;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
pub(crate) struct User {
    pub uid: String,
    login: Option<String>,
    display_name: Option<String>,
}

impl User {
    pub fn named(uid: String, login: String) -> Self {
        Self {
            uid,
            login: Some(login),
            display_name: None,
        }
    }
    pub fn drive_label(&self) -> &str {
        [self.login.as_deref(), self.display_name.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|value| !value.is_empty() && !value.chars().any(char::is_control))
            .unwrap_or("YadClient")
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Dir,
    File,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Resource {
    #[serde(rename = "type")]
    pub kind: Kind,
    pub name: String,
    pub path: String,
    pub size: Option<i64>,
    pub created: String,
    pub modified: String,
    pub revision: Option<u64>,
    pub md5: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail_content_hash: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct Identity {
    pub path: String,
    pub version: String,
}

impl Resource {
    pub fn identity(&self) -> Identity {
        let version = match self.kind {
            Kind::Dir => String::new(),
            Kind::File => self
                .etag
                .clone()
                .or_else(|| self.mail_content_hash.clone())
                .or_else(|| self.md5.clone())
                .or_else(|| self.revision.map(|n| n.to_string()))
                .unwrap_or_else(|| self.modified.clone()),
        };
        Identity {
            path: self.path.clone(),
            version,
        }
    }

    pub fn length(&self) -> Result<i64> {
        match self.kind {
            Kind::Dir => Ok(0),
            Kind::File => self
                .size
                .filter(|size| *size >= 0)
                .ok_or_else(|| format!("Missing file size for {}", self.path).into()),
        }
    }

    pub fn versioned(&self) -> bool {
        self.etag.is_some()
            || self.mail_content_hash.is_some()
            || self.md5.as_ref().is_some_and(|s| !s.is_empty())
            || self.revision.is_some()
    }
}
