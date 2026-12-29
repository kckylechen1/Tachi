//! Version 1 admits only text history and client-executed function tools.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Envelope {
    pub v: u8,
    pub request: Request,
}

impl Envelope {
    pub fn decode(bytes: &[u8]) -> Result<Request, &'static str> {
        match serde_json::from_slice(bytes) {
            Ok(Self { v: 1, request }) => Ok(request),
            Err(error) if error.is_data() => {
                // Only inspect rejected frames. The strict decoder still rejects duplicate
                // keys and unknown fields before a request can reach admission or invoke.
                if serde_json::from_slice::<Value>(bytes).is_ok_and(|frame| {
                    frame["v"] == 1
                        && matches!(frame["request"]["op"].as_str(), Some("admit" | "invoke"))
                        && frame["request"]["call"].get("budget_micros").is_some()
                }) {
                    return Err("call_budget_retired");
                }
                Err("invalid_request")
            }
            _ => Err("invalid_request"),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    Hello {},
    Admit {
        id: String,
        scope: Scope,
        alias: String,
        call: Call,
    },
    Invoke {
        id: String,
        scope: Scope,
        binding: Uuid,
        call: Call,
    },
    Receipt {
        id: String,
        scope: Scope,
        binding: Uuid,
    },
    Cancel {
        id: String,
        scope: Scope,
        binding: Uuid,
    },
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    agent: String,
    purpose: String,
    pub(super) conversation: Uuid,
    pub(super) turn: Uuid,
}

impl Scope {
    pub fn agent(&self) -> &str {
        &self.agent
    }

    pub fn purpose(&self) -> &str {
        &self.purpose
    }

    pub fn allowed(&self) -> bool {
        identifier(&self.agent) && identifier(&self.purpose)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Reasoning {
    pub effort: ReasoningEffort,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum ReasoningEffort {
    Low,
    Medium,
    High,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Call {
    pub deadline_ms: u64,
    pub stream: bool,
    pub max_output_tokens: u32,
    pub input: Vec<Item>,
    #[serde(default)]
    instructions: String,
    #[serde(default)]
    tools: Vec<Tool>,
    temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Reasoning>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Item {
    Message {
        role: Role,
        content: Vec<Part>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    FunctionCallOutput {
        call_id: String,
        output: String,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Role {
    User,
    Assistant,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Part {
    InputText { text: String },
    OutputText { text: String },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Tool {
    #[serde(rename = "type")]
    kind: Function,
    name: String,
    description: String,
    parameters: Value,
    strict: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Function {
    Function,
}

fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

impl Call {
    pub fn body(&self, model: &str) -> Result<Value, &'static str> {
        let (deadline, tokens) = if self.reasoning.is_some() {
            if self.temperature.is_some() {
                return Err("unsupported_request");
            }
            (300_000, 32_768)
        } else {
            (60_000, 8192)
        };
        if !(1..=deadline).contains(&self.deadline_ms)
            || !(1..=tokens).contains(&self.max_output_tokens)
            || self.input.is_empty()
            || self.input.len() > 128
            || self.tools.len() > 64
            || self.temperature.is_some_and(|t| !(0.0..=2.0).contains(&t))
        {
            return Err("unsupported_request");
        }
        for item in &self.input {
            let valid = match item {
                Item::Message { role, content } => {
                    !content.is_empty()
                        && content.iter().all(|p| {
                            matches!(
                                (role, p),
                                (Role::User, Part::InputText { .. })
                                    | (Role::Assistant, Part::OutputText { .. })
                            )
                        })
                }
                Item::FunctionCall { call_id, name, .. } => identifier(call_id) && identifier(name),
                Item::FunctionCallOutput { call_id, .. } => identifier(call_id),
            };
            if !valid {
                return Err("unsupported_history");
            }
        }
        if self
            .tools
            .iter()
            .any(|t| !identifier(&t.name) || !t.parameters.is_object())
            || serde_json::to_vec(&self.tools)
                .map_err(|_| "invalid_schema")?
                .len()
                > 64 * 1024
        {
            return Err("unsupported_tools");
        }
        let mut body = json!({"model":model,"input":self.input,"max_output_tokens":self.max_output_tokens,"stream":self.stream,"store":false});
        if !self.instructions.is_empty() {
            body["instructions"] = json!(self.instructions);
        }
        if let Some(reasoning) = self.reasoning {
            body["reasoning"] = json!({"effort": reasoning.effort});
        }
        if let Some(t) = self.temperature {
            body["temperature"] = json!(t);
        }
        if !self.tools.is_empty() {
            body["tools"] = json!(self.tools);
            body["tool_choice"] = json!("auto");
            body["parallel_tool_calls"] = json!(true);
        }
        Ok(body)
    }
}

pub(super) fn charge(
    input: u64,
    output: u64,
    prompt_rate: u64,
    completion_rate: u64,
) -> Option<u64> {
    let total = u128::from(input) * u128::from(prompt_rate);
    let total = total.checked_add(u128::from(output) * u128::from(completion_rate))?;
    total.div_ceil(1_000_000).try_into().ok()
}

pub(super) fn charge_with_cached(
    input: u64,
    cached_input: u64,
    output: u64,
    prompt_rate: u64,
    cached_prompt_rate: Option<u64>,
    completion_rate: u64,
) -> Option<u64> {
    let cached = cached_input.min(input);
    if cached == 0 {
        return charge(input, output, prompt_rate, completion_rate);
    }
    let uncached = input - cached;
    let cached_rate = cached_prompt_rate.unwrap_or(prompt_rate);
    let total = u128::from(uncached)
        .checked_mul(prompt_rate.into())?
        .checked_add(u128::from(cached).checked_mul(cached_rate.into())?)?
        .checked_add(u128::from(output).checked_mul(completion_rate.into())?)?;
    total.div_ceil(1_000_000).try_into().ok()
}
