/// Default Agent tools and read-only connection discovery. Management routes
/// are callable only through separately admitted owner operations.
pub const STANDARD_MINIMAL_TOOL_PATTERNS: &[&str] = &[
    "tachi_memory",
    "tachi_task",
    "tachi_staff",
    "tachi_a2a",
    "vault_connections",
];

/// Workers share discovery but keep their own action allow-list.
pub const DELEGATE_MINIMAL_TOOL_PATTERNS: &[&str] = STANDARD_MINIMAL_TOOL_PATTERNS;
