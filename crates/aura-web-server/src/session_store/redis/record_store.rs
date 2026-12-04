//! Redis-backed record store, so a record one instance writes is the one
//! every other instance reads.
//!
//! Key schema (under the configured `key_prefix`, default `aura`):
//!
//! | Key                                 | Type       | Purpose                                |
//! | ----------------------------------- | ---------- | -------------------------------------- |
//! | `{p}:rec:{namespace}:r:{key}`       | hash       | `d` value, `g` group                   |
//! | `{p}:rec:{namespace}:g:{group}`     | sorted set | the keys in a group, for `list`        |
//! | `{p}:rec:{namespace}:e:g:{group}`   | sorted set | a group's keys by expiry, for pruning  |
//!
//! A namespace holds no `:`, so two namespaces never share a key. Every
//! member of a group's index scores 0, so `ZRANGEBYLEX` pages it in byte
//! order. Its `e:` twin holds the same keys, each scored with the Unix time
//! in ms its record expires. A record's hash expires with its TTL, and each
//! write stretches its indexes' TTLs to at least the record's, so an index
//! outlives every record in it. An expired record leaves its key in its
//! indexes until a write or a `list` prunes it. Every write and every read of
//! a run of an index is one Lua script, so the layout suits a single instance
//! or sentinel; Redis Cluster would need hash-tagged keys and is out of scope.

use std::time::Duration;

use async_trait::async_trait;
use aura::session_store::{RecordExpect, RecordStore, SessionStoreError};
use redis::aio::ConnectionManager;
use redis::{AsyncCommands, Script};

use super::{millis, request_err};

/// The most expired keys a write prunes from the group index it touches.
const STALE_PER_WRITE: usize = 16;

/// The most index members one `LIST` script reads.
const READS_PER_LIST: usize = 256;

/// KEYS[1] = record hash; KEYS[2], KEYS[3] = group index and its expiry
/// twin, present only when the record joins a group.
/// ARGV[1] = value; ARGV[2] = TTL in ms; ARGV[3] = key; ARGV[4] = `any` or
/// `absent`; ARGV[5] = the namespace's key prefix; ARGV[6] = the most
/// expired keys to prune from the group index; ARGV[7] = the group, with
/// KEYS[2].
/// Returns 1 when it wrote, or 0 when the stored record does not meet the
/// expectation.
///
/// The group index sheds up to ARGV[6] keys whose twin score has passed and
/// whose record is gone or in another group. A write adds at most one key to
/// an index, so an index stays near its live keys however long it lives.
const PUT: &str = r"
if ARGV[4] == 'absent' and redis.call('EXISTS', KEYS[1]) == 1 then
  return 0
end
local clock = redis.call('TIME')
local now = tonumber(clock[1]) * 1000 + math.floor(tonumber(clock[2]) / 1000)
local ttl = tonumber(ARGV[2])
local prefix = ARGV[5]
local batch = tonumber(ARGV[6])
local group = ARGV[7]
local old = redis.call('HGET', KEYS[1], 'g')
redis.call('HSET', KEYS[1], 'd', ARGV[1])
if group then
  redis.call('HSET', KEYS[1], 'g', group)
else
  redis.call('HDEL', KEYS[1], 'g')
end
if old and old ~= group then
  redis.call('ZREM', prefix .. 'g:' .. old, ARGV[3])
  redis.call('ZREM', prefix .. 'e:g:' .. old, ARGV[3])
end
redis.call('PEXPIRE', KEYS[1], ttl)
if group then
  redis.call('ZADD', KEYS[2], 0, ARGV[3])
  redis.call('ZADD', KEYS[3], now + ttl, ARGV[3])
  for j = 2, 3 do
    if redis.call('PTTL', KEYS[j]) < ttl then
      redis.call('PEXPIRE', KEYS[j], ttl)
    end
  end
  local stale = redis.call('ZRANGEBYSCORE', KEYS[3], '-inf', now, 'LIMIT', 0, batch)
  for _, key in ipairs(stale) do
    if redis.call('HGET', prefix .. 'r:' .. key, 'g') ~= group then
      redis.call('ZREM', KEYS[2], key)
      redis.call('ZREM', KEYS[3], key)
    end
  end
end
return 1
";

/// KEYS[1] = the group index to page; KEYS[2] = its expiry twin. ARGV[1] =
/// the first `ZRANGEBYLEX` bound; ARGV[2] = limit; ARGV[3] = the most
/// members to read; ARGV[4] = the prefix of a record hash key; ARGV[5] = the
/// bytes of values the page may still take; ARGV[6] = the group.
/// Returns the bound to resume from, empty once the index is read to its
/// end, `limit` records are found or a record's value takes the page past
/// ARGV[5], and up to `limit` `{key, value}` pairs in key order, the last
/// being that record. Each member read whose record is gone or in another
/// group is pruned from the index and its twin.
const LIST: &str = r"
local found = {}
local from = ARGV[1]
local limit = tonumber(ARGV[2])
local budget = tonumber(ARGV[3])
local room = tonumber(ARGV[5])
while #found < limit do
  if budget == 0 then
    return {from, found}
  end
  local want = math.min(limit - #found, budget)
  local keys = redis.call('ZRANGEBYLEX', KEYS[1], from, '+', 'LIMIT', 0, want)
  budget = budget - #keys
  for _, key in ipairs(keys) do
    local record = redis.call('HMGET', ARGV[4] .. key, 'd', 'g')
    if record[1] and record[2] == ARGV[6] then
      found[#found + 1] = {key, record[1]}
      room = room - #record[1]
      if room < 0 then
        return {'', found}
      end
    else
      redis.call('ZREM', KEYS[1], key)
      redis.call('ZREM', KEYS[2], key)
    end
  end
  if #keys < want then
    break
  end
  from = '(' .. keys[#keys]
end
return {'', found}
";

/// KEYS[1] = record hash. ARGV[1] = key; ARGV[2] = the namespace's key
/// prefix.
/// Returns 1 when it removed the record, or 0 when there is no record. It
/// removes the hash, and the key from the indexes of the group the hash
/// names.
const DELETE: &str = r"
if redis.call('EXISTS', KEYS[1]) == 0 then
  return 0
end
local group = redis.call('HGET', KEYS[1], 'g')
redis.call('DEL', KEYS[1])
if group then
  redis.call('ZREM', ARGV[2] .. 'g:' .. group, ARGV[1])
  redis.call('ZREM', ARGV[2] .. 'e:g:' .. group, ARGV[1])
end
return 1
";

pub struct RedisRecordStore {
    conn: ConnectionManager,
    key_prefix: String,
    put_script: Script,
    list_script: Script,
    delete_script: Script,
}

impl RedisRecordStore {
    pub fn new(conn: ConnectionManager, key_prefix: &str) -> Self {
        Self {
            conn,
            key_prefix: key_prefix.to_string(),
            put_script: Script::new(PUT),
            list_script: Script::new(LIST),
            delete_script: Script::new(DELETE),
        }
    }

    fn namespace_prefix(&self, namespace: &str) -> String {
        format!("{}:rec:{namespace}:", self.key_prefix)
    }
}

#[async_trait]
impl RecordStore for RedisRecordStore {
    async fn put(
        &self,
        namespace: &str,
        key: &str,
        value: Vec<u8>,
        ttl: Duration,
        group: Option<&str>,
        expect: RecordExpect,
    ) -> Result<bool, SessionStoreError> {
        let prefix = self.namespace_prefix(namespace);
        let expect = match expect {
            RecordExpect::Any => "any",
            RecordExpect::Absent => "absent",
        };
        let mut invocation = self.put_script.prepare_invoke();
        invocation
            .key(format!("{prefix}r:{key}"))
            .arg(value)
            .arg(millis(ttl))
            .arg(key)
            .arg(expect)
            .arg(&prefix)
            .arg(STALE_PER_WRITE);
        if let Some(group) = group {
            invocation
                .key(format!("{prefix}g:{group}"))
                .key(format!("{prefix}e:g:{group}"))
                .arg(group);
        }
        let mut conn = self.conn.clone();
        let written: i64 = invocation
            .invoke_async(&mut conn)
            .await
            .map_err(request_err)?;
        Ok(written == 1)
    }

    async fn get(&self, namespace: &str, key: &str) -> Result<Option<Vec<u8>>, SessionStoreError> {
        let hash = format!("{}r:{key}", self.namespace_prefix(namespace));
        let mut conn = self.conn.clone();
        conn.hget(hash, "d").await.map_err(request_err)
    }

    async fn list(
        &self,
        namespace: &str,
        group: &str,
        after: Option<&str>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<Vec<(String, Vec<u8>)>, SessionStoreError> {
        let prefix = self.namespace_prefix(namespace);
        let index = format!("{prefix}g:{group}");
        let twin = format!("{prefix}e:g:{group}");
        let mut from = after.map_or_else(|| "-".to_owned(), |after| format!("({after}"));
        let mut listed = Vec::new();
        let mut room = max_bytes;
        let mut conn = self.conn.clone();

        // Each script reads a bounded run of the index, so a long run of
        // members with no live record takes several calls, not one long one.
        while listed.len() < limit {
            let (resume, found): (String, Vec<(String, Vec<u8>)>) = self
                .list_script
                .prepare_invoke()
                .key(&index)
                .key(&twin)
                .arg(&from)
                .arg(limit - listed.len())
                .arg(READS_PER_LIST)
                .arg(format!("{prefix}r:"))
                .arg(room)
                .arg(group)
                .invoke_async(&mut conn)
                .await
                .map_err(request_err)?;
            for (key, value) in found {
                room = room.saturating_sub(value.len());
                listed.push((key, value));
            }
            if resume.is_empty() {
                break;
            }
            from = resume;
        }
        Ok(listed)
    }

    async fn delete(&self, namespace: &str, key: &str) -> Result<bool, SessionStoreError> {
        let prefix = self.namespace_prefix(namespace);
        let mut conn = self.conn.clone();
        let deleted: i64 = self
            .delete_script
            .prepare_invoke()
            .key(format!("{prefix}r:{key}"))
            .arg(key)
            .arg(&prefix)
            .invoke_async(&mut conn)
            .await
            .map_err(request_err)?;
        Ok(deleted == 1)
    }
}

#[cfg(all(test, feature = "integration-session-store"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_list_script_reads_no_more_than_its_budget() {
        let url = std::env::var("AURA_TEST_REDIS_URL")
            .unwrap_or_else(|_| "redis://127.0.0.1:6379".to_owned());
        let mut conn = redis::Client::open(url)
            .unwrap()
            .get_multiplexed_async_connection()
            .await
            .unwrap();
        let prefix = format!("aura:test:{}:rec:ns:", uuid::Uuid::new_v4().simple());
        let index = format!("{prefix}g:c1");
        let mut zadd = redis::cmd("ZADD");
        zadd.arg(&index);
        for i in 0..30 {
            zadd.arg(0).arg(format!("dead/{i:02}"));
        }
        redis::pipe()
            .add_command(zadd)
            .pexpire(&index, 60_000)
            .query_async::<()>(&mut conn)
            .await
            .unwrap();

        let (resume, found): (String, Vec<(String, Vec<u8>)>) = Script::new(LIST)
            .prepare_invoke()
            .key(&index)
            .key(format!("{prefix}e:g:c1"))
            .arg("-")
            .arg(10)
            .arg(12)
            .arg(format!("{prefix}r:"))
            .arg(1024)
            .arg("c1")
            .invoke_async(&mut conn)
            .await
            .unwrap();

        assert_eq!(resume, "(dead/11");
        assert!(found.is_empty());
        let left: usize = redis::cmd("ZCARD")
            .arg(&index)
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(left, 18, "only the members read were pruned");
    }
}
