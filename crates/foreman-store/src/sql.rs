//! SQLite row decoding and cached query helpers that return [`StoreResult`].

use std::str::FromStr;

use rusqlite::{Connection, OptionalExtension as _, Params, Row};
use serde::de::DeserializeOwned;

use crate::error::{
    StoreError, StoreResult, sql_to_bool, sql_to_u16, sql_to_u32, sql_to_u64, u64_to_sql,
};

pub fn opt_u64_to_sql(value: Option<u64>, field: &'static str) -> StoreResult<Option<i64>> {
    value.map(|v| u64_to_sql(v, field)).transpose()
}

pub fn query_opt<T, P: Params>(
    conn: &Connection,
    sql: &str,
    params: P,
    mut parse: impl FnMut(&Row<'_>) -> StoreResult<T>,
) -> StoreResult<Option<T>> {
    let mut stmt = conn.prepare_cached(sql)?;
    stmt.query_row(params, |row| Ok(parse(row)))
        .optional()?
        .transpose()
}

pub fn query_vec<T, P: Params>(
    conn: &Connection,
    sql: &str,
    params: P,
    mut parse: impl FnMut(&Row<'_>) -> StoreResult<T>,
) -> StoreResult<Vec<T>> {
    let mut stmt = conn.prepare_cached(sql)?;
    let mut rows = stmt.query(params)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(parse(row)?);
    }
    Ok(out)
}

/// Decodes store values with range, enum, JSON, and strict boolean validation.
pub trait RowExt {
    fn get_u64(&self, idx: usize, field: &'static str) -> StoreResult<u64>;
    fn get_opt_u64(&self, idx: usize, field: &'static str) -> StoreResult<Option<u64>>;
    fn get_u32(&self, idx: usize, field: &'static str) -> StoreResult<u32>;
    fn get_opt_u32(&self, idx: usize, field: &'static str) -> StoreResult<Option<u32>>;
    fn get_opt_u16(&self, idx: usize, field: &'static str) -> StoreResult<Option<u16>>;
    fn get_bool(&self, idx: usize, field: &'static str) -> StoreResult<bool>;
    fn get_enum<E: FromStr>(&self, idx: usize) -> StoreResult<E>
    where
        StoreError: From<E::Err>;
    fn get_opt_enum<E: FromStr>(&self, idx: usize) -> StoreResult<Option<E>>
    where
        StoreError: From<E::Err>;
    fn get_json<T: DeserializeOwned>(&self, idx: usize) -> StoreResult<T>;
    fn get_opt_json<T: DeserializeOwned>(&self, idx: usize) -> StoreResult<Option<T>>;
}

impl RowExt for Row<'_> {
    fn get_u64(&self, idx: usize, field: &'static str) -> StoreResult<u64> {
        sql_to_u64(self.get(idx)?, field)
    }

    fn get_opt_u64(&self, idx: usize, field: &'static str) -> StoreResult<Option<u64>> {
        self.get::<_, Option<i64>>(idx)?
            .map(|v| sql_to_u64(v, field))
            .transpose()
    }

    fn get_u32(&self, idx: usize, field: &'static str) -> StoreResult<u32> {
        sql_to_u32(self.get(idx)?, field)
    }

    fn get_opt_u32(&self, idx: usize, field: &'static str) -> StoreResult<Option<u32>> {
        self.get::<_, Option<i64>>(idx)?
            .map(|v| sql_to_u32(v, field))
            .transpose()
    }

    fn get_opt_u16(&self, idx: usize, field: &'static str) -> StoreResult<Option<u16>> {
        self.get::<_, Option<i64>>(idx)?
            .map(|v| sql_to_u16(v, field))
            .transpose()
    }

    fn get_bool(&self, idx: usize, field: &'static str) -> StoreResult<bool> {
        sql_to_bool(self.get(idx)?, field)
    }

    fn get_enum<E: FromStr>(&self, idx: usize) -> StoreResult<E>
    where
        StoreError: From<E::Err>,
    {
        Ok(E::from_str(&self.get::<_, String>(idx)?)?)
    }

    fn get_opt_enum<E: FromStr>(&self, idx: usize) -> StoreResult<Option<E>>
    where
        StoreError: From<E::Err>,
    {
        self.get::<_, Option<String>>(idx)?
            .map(|s| Ok(E::from_str(&s)?))
            .transpose()
    }

    fn get_json<T: DeserializeOwned>(&self, idx: usize) -> StoreResult<T> {
        Ok(serde_json::from_str(&self.get::<_, String>(idx)?)?)
    }

    fn get_opt_json<T: DeserializeOwned>(&self, idx: usize) -> StoreResult<Option<T>> {
        self.get::<_, Option<String>>(idx)?
            .map(|s| Ok(serde_json::from_str(&s)?))
            .transpose()
    }
}
