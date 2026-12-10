use crate::{
    Result,
    provider::{Kind, ROOT, Resource},
};
use percent_encoding::percent_decode_str;
use reqwest::Url;
use time::{
    OffsetDateTime,
    format_description::well_known::{Rfc2822, Rfc3339},
};
use windows::{
    Data::Xml::Dom::{IXmlNode, XmlDocument, XmlLoadSettings, XmlNodeList},
    Foundation::PropertyValue,
    core::{HSTRING, Interface, h},
};

pub(super) struct Properties {
    pub resource: Resource,
    pub available: Option<u64>,
    pub used: Option<u64>,
}

fn select(node: &IXmlNode, path: &str) -> Result<XmlNodeList> {
    let ns = PropertyValue::CreateString(h!("xmlns:d='DAV:'"))?;
    Ok(node.SelectNodesNS(&HSTRING::from(path), &ns)?)
}

fn value(node: &IXmlNode, path: &str) -> Result<String> {
    let nodes = select(node, path)?;
    if nodes.Length()? != 1 {
        return Err(format!("Missing or ambiguous WebDAV element {path}").into());
    }
    Ok(nodes.GetAt(0)?.InnerText()?.to_string())
}

fn remote_path(base: &Url, href: &str) -> Result<String> {
    let url = base.join(href)?;
    if url.origin() != base.origin() || url.query().is_some() || url.fragment().is_some() {
        return Err("Unexpected WebDAV resource URL".into());
    }
    let mut parts = Vec::new();
    let relative = url
        .path()
        .strip_prefix('/')
        .ok_or("Invalid WebDAV resource URL")?;
    let relative = relative.strip_suffix('/').unwrap_or(relative);
    if relative.is_empty() {
        return Ok(ROOT.to_owned());
    }
    for encoded in relative.split('/') {
        if encoded.is_empty() {
            return Err("Invalid WebDAV path component".into());
        }
        let part = percent_decode_str(encoded).decode_utf8()?;
        if matches!(part.as_ref(), "." | "..") || part.contains(['/', '\0']) {
            return Err("Invalid WebDAV path component".into());
        }
        parts.push(part.into_owned());
    }
    Ok(format!("{ROOT}{}", parts.join("/")))
}

pub(super) fn strong_tag(value: &str) -> bool {
    value.len() >= 2
        && value.starts_with('"')
        && value.ends_with('"')
        && value[1..value.len() - 1]
            .bytes()
            .all(|b| b >= 0x21 && b != b'"' && b != 0x7f)
}

pub(super) fn is_mail_content_hash(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn timestamp(value: &str) -> Result<String> {
    Ok(OffsetDateTime::parse(value, &Rfc2822)
        .or_else(|_| OffsetDateTime::parse(value, &Rfc3339))?
        .format(&Rfc3339)?)
}

fn properties(response: IXmlNode, base: &Url) -> Result<Properties> {
    let path = remote_path(base, value(&response, "d:href")?.trim())?;
    let mut resource = Resource {
        name: path.rsplit('/').next().unwrap_or("").to_owned(),
        path,
        kind: Kind::File,
        size: None,
        created: String::new(),
        modified: String::new(),
        revision: None,
        md5: None,
        etag: None,
        mail_content_hash: None,
        sha256: None,
    };
    let (mut available, mut used) = (None, None);
    let mut typed = false;
    for group in select(&response, "d:propstat")? {
        if value(&group, "d:status")?.split_whitespace().nth(1) != Some("200") {
            continue;
        }
        for node in select(&group, "d:prop/d:*")? {
            let name = node.NodeName()?.to_string();
            let text = node.InnerText()?.to_string();
            let text = text.trim();
            match name.rsplit(':').next().unwrap() {
                "resourcetype" => {
                    typed = true;
                    if select(&node, "d:collection")?.Length()? > 0 {
                        resource.kind = Kind::Dir;
                    }
                }
                "getcontentlength" if !text.is_empty() => resource.size = Some(text.parse()?),
                "getetag" if strong_tag(text) => resource.etag = Some(text.into()),
                "getetag" if is_mail_content_hash(text) => {
                    resource.mail_content_hash = Some(text.into())
                }
                "getlastmodified" if !text.is_empty() => resource.modified = timestamp(text)?,
                "creationdate" if !text.is_empty() => resource.created = timestamp(text)?,
                "quota-available-bytes" => available = text.parse().ok(),
                "quota-used-bytes" => used = text.parse().ok(),
                _ => {}
            }
        }
    }
    if !typed {
        return Err("WebDAV did not return the resource type".into());
    }
    if resource.created.is_empty() {
        resource.created.clone_from(&resource.modified);
    }
    resource.length()?;
    Ok(Properties {
        resource,
        available,
        used,
    })
}

pub(super) fn parse(xml: &str, base: &Url) -> Result<Vec<Properties>> {
    let document = XmlDocument::new()?;
    let settings = XmlLoadSettings::new()?;
    settings.SetProhibitDtd(true)?;
    settings.SetResolveExternals(false)?;
    document.LoadXmlWithSettings(&HSTRING::from(xml), &settings)?;
    let root = document.cast::<IXmlNode>()?;
    let responses = select(&root, "/d:multistatus/d:response")?;
    if responses.Length()? == 0 {
        return Err("Empty WebDAV multistatus response".into());
    }
    responses
        .into_iter()
        .map(|response| properties(response, base))
        .collect()
}
