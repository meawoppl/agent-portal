use claude_codes::io::ResultMessage;
use serde::Deserialize;
use shared::claude_cost::ClaudeResultCost;

pub(crate) struct ResultDetails {
    pub uuid: Option<String>,
    pub cost: ClaudeResultCost,
    pub total_cost_usd: f64,
    pub tokens: Option<[i64; 4]>,
    pub is_error: bool,
    pub result: Option<String>,
    pub errors: Vec<String>,
    pub api_error_status: Option<u16>,
}

impl ResultDetails {
    pub(crate) fn decode(content: &serde_json::Value) -> serde_json::Result<Self> {
        let result = ResultMessage::deserialize(content)?;
        Ok(Self {
            cost: ClaudeResultCost::from_result(&result),
            tokens: result.usage.map(|u| {
                [
                    u.input_tokens as i64,
                    u.output_tokens as i64,
                    u.cache_creation_input_tokens as i64,
                    u.cache_read_input_tokens as i64,
                ]
            }),
            uuid: result.uuid,
            total_cost_usd: result.total_cost_usd,
            is_error: result.is_error,
            result: result.result,
            errors: result.errors,
            api_error_status: result.api_error_status,
        })
    }
}
