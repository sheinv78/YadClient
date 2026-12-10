use super::*;
use std::collections::VecDeque;

pub(super) type Token = [u8; 32];

#[derive(Default)]
pub(super) struct Tokens(VecDeque<(Token, Instant, Resource)>);

impl Entry {
    pub(super) fn has_copy(&self) -> bool {
        self.pending.as_ref().is_some_and(|p| p.copied.is_some())
    }

    pub(super) fn finish_copy(&mut self, volume: &Volume) -> OperationResult<()> {
        if self.has_copy() {
            self.publish(volume).map_err(status)?;
            if self.deleted {
                return Err(STATUS_FILE_INVALID);
            }
        }
        Ok(())
    }
}

impl Volume {
    pub(super) fn copy_token(
        &self,
        source: &Node,
        length: u64,
        ttl_ms: u32,
    ) -> OperationResult<(Token, u64)> {
        let e = source.entry.lock().unwrap();
        let r = &e.resource;
        let size = r.length().map_err(status)? as u64;
        if self.disk.provider() != crate::Provider::Yandex
            || e.pending.is_some()
            || e.deleted
            || e.deleting
            || e.is_dir()
            || size == 0
            || length < size
            || !r
                .sha256
                .as_ref()
                .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(STATUS_OFFLOAD_READ_FILE_NOT_SUPPORTED);
        }
        let token: Token = crate::journal::unique_id()
            .map_err(status)?
            .into_bytes()
            .try_into()
            .map_err(|_| STATUS_INTERNAL_ERROR)?;
        let ttl = if ttl_ms == 0 {
            60_000
        } else {
            ttl_ms.min(300_000)
        };
        let mut tokens = self.copy_tokens.lock().unwrap();
        tokens.0.retain(|(_, expiry, _)| *expiry > Instant::now());
        if tokens.0.len() >= 256 {
            tokens.0.pop_front();
        }
        tokens.0.push_back((
            token,
            Instant::now() + Duration::from_millis(ttl.into()),
            r.clone(),
        ));
        Ok((token, size))
    }

    pub(super) fn write_copy(&self, dest: &Node, token: Token, length: u64) -> OperationResult<()> {
        let source = self
            .copy_tokens
            .lock()
            .unwrap()
            .0
            .iter()
            .find(|(id, expiry, _)| id == &token && *expiry > Instant::now())
            .map(|(_, _, r)| r.clone())
            .ok_or(STATUS_OFFLOAD_WRITE_FILE_NOT_SUPPORTED)?;
        if source.size.and_then(|v| u64::try_from(v).ok()) != Some(length) {
            return Err(STATUS_OFFLOAD_WRITE_FILE_NOT_SUPPORTED);
        }
        let _contents = dest.contents.lock().unwrap();
        let mut pending = {
            let mut e = dest.entry.lock().unwrap();
            if e.is_dir()
                || e.deleted
                || e.deleting
                || e.has_copy()
                || !e.resource.created.is_empty()
                || e.resource.versioned()
                || e.resource.path == source.path
                || e.length(&self.spool).map_err(status)? > length
            {
                return Err(STATUS_OFFLOAD_WRITE_FILE_NOT_SUPPORTED);
            }
            e.naming_until = None;
            e.pending
                .clone()
                .ok_or(STATUS_OFFLOAD_WRITE_FILE_NOT_SUPPORTED)?
        };
        pending
            .prepare_copy(&self.spool, self.disk.as_ref(), &source)
            .map_err(status)?;
        let mut e = dest.entry.lock().unwrap();
        e.pending = Some(pending);
        e.content_generation += 1;
        Ok(())
    }
}
