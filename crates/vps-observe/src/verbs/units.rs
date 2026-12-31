use std::collections::HashMap;

use serde::Serialize;

use crate::child::Source;
use crate::config::RuntimeConfig;
use crate::error::ObserveError;
use crate::session::Session;
use crate::text::{date, name};

#[derive(Serialize)]
pub(super) struct Summary<'a> {
    units: Vec<Row<'a>>,
}

#[derive(Serialize)]
struct Row<'a> {
    unit: &'a str,
    load_state: Option<String>,
    active_state: Option<String>,
    sub_state: Option<String>,
    main_pid: Option<u32>,
    active_enter_timestamp: Option<String>,
    n_restarts: Option<u32>,
}

pub(super) fn status<'a>(
    config: &RuntimeConfig,
    units: &'a [String],
    session: &mut Session<'_>,
) -> Result<Summary<'a>, ObserveError> {
    let units = units
        .iter()
        .map(|unit| {
            // systemctl prints properties in its own order, so `--value` would lose their names.
            let args = [
                "show",
                "--property=Id,LoadState,ActiveState,SubState,MainPID,ActiveEnterTimestamp,NRestarts",
                "--",
                unit,
            ]
            .map(str::to_owned);
            let source = Source::spawn(config, &config.tools.systemctl, &args, None)?;
            row(unit, &session.collect(source)?)
        })
        .collect::<Result<_, _>>()?;
    Ok(Summary { units })
}

fn row<'a>(unit: &'a str, output: &[u8]) -> Result<Row<'a>, ObserveError> {
    let output = std::str::from_utf8(output).map_err(|_| ObserveError::SourceInvalid)?;
    let properties: HashMap<&str, &str> = output
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    let property = |key: &str| properties.get(key).copied();
    if property("Id") != Some(unit) {
        return Err(ObserveError::SourceInvalid);
    }
    Ok(Row {
        unit,
        load_state: property("LoadState").and_then(name),
        active_state: property("ActiveState").and_then(name),
        sub_state: property("SubState").and_then(name),
        main_pid: property("MainPID").and_then(|pid| pid.parse().ok()),
        active_enter_timestamp: property("ActiveEnterTimestamp").and_then(date),
        n_restarts: property("NRestarts").and_then(|count| count.parse().ok()),
    })
}
