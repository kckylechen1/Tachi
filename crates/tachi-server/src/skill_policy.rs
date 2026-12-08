pub(crate) fn dispatch_stage_key(stage: Option<&str>) -> String {
    stage
        .unwrap_or("")
        .to_ascii_lowercase()
        .split(':')
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

pub(crate) fn dispatch_stage_instruction(stage_key: &str) -> Option<String> {
    if stage_key == "auto" {
        Some(
            "IMPORTANT: Produce a plan first. Do NOT execute directly. \
             Wait for the operator to review the plan and trigger the execute stage."
                .to_string(),
        )
    } else {
        None
    }
}

pub(crate) fn dedupe_preserve_order(items: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    items.retain(|item| seen.insert(item.clone()));
}

#[cfg(test)]
mod tests {
    use tachi_dispatch::{SUPERPOWER_EXECUTING_PLANS, SUPERPOWER_SUBAGENT_DRIVEN_DEVELOPMENT};

    /// #1690 C3 S1 re-anchor: the stage→skills map is retired, so the
    /// executor-vs-planner skill split the old map guarded now lives in the
    /// profiles' STATIC reviewed skill lists — the only surviving skill source
    /// for a dispatch. An executor profile carries the execution skill and NOT
    /// the subagent-factory skill; the planner carries the subagent factory.
    #[test]
    fn executor_profiles_carry_execution_skills_but_not_the_subagent_factory() {
        let impl_profile =
            tachi_dispatch::resolve_dispatch_profile("glm_impl").expect("glm_impl profile");
        let impl_skills = tachi_dispatch::profile_required_skill_ids(impl_profile);
        assert!(
            impl_skills.contains(&SUPERPOWER_EXECUTING_PLANS.to_string()),
            "executor static skills must carry the execution skill: {impl_skills:?}"
        );
        assert!(
            !impl_skills.contains(&SUPERPOWER_SUBAGENT_DRIVEN_DEVELOPMENT.to_string()),
            "executor static skills must NOT carry the subagent factory: {impl_skills:?}"
        );

        let plan_profile =
            tachi_dispatch::resolve_dispatch_profile("claude_plan").expect("claude_plan profile");
        let plan_skills = tachi_dispatch::profile_required_skill_ids(plan_profile);
        assert!(
            plan_skills.contains(&SUPERPOWER_SUBAGENT_DRIVEN_DEVELOPMENT.to_string()),
            "planner static skills must carry the subagent factory: {plan_skills:?}"
        );
    }
}
