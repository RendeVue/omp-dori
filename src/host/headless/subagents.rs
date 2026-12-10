use serde::Deserialize;

use super::Inner;
use crate::proto::WorkSubagent;

#[derive(Deserialize)]
struct Roster {
    subagents: Vec<WorkSubagent>,
}

impl Inner {
    pub(super) async fn read_subagents(&self) -> Result<Vec<WorkSubagent>, String> {
        let reply = self
            .call("get_subagents", &[])
            .await
            .map_err(|error| format!("get_subagents: {error}"))?;
        if !reply.success {
            return Err(reply
                .error
                .unwrap_or_else(|| "OMP refused get_subagents".into()));
        }
        let data = reply.data.ok_or("OMP returned no subagent roster")?;
        let roster: Roster = serde_json::from_value(data)
            .map_err(|error| format!("OMP returned an invalid subagent roster: {error}"))?;
        Ok(roster.subagents)
    }
}
