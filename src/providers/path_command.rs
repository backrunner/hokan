use std::sync::Arc;

use crate::{
    completion::{
        Candidate, CandidateAction, CandidateKind, CandidateProvider, CandidateSource,
        Completeness, CompletionContext, CursorPlacement, ProviderOutput, TextEdit,
    },
    platform::CommandPathCache,
};

pub struct PathCommandProvider {
    commands: Arc<CommandPathCache>,
}

impl PathCommandProvider {
    #[must_use]
    pub fn new(commands: Arc<CommandPathCache>) -> Self {
        Self { commands }
    }
}

impl CandidateProvider for PathCommandProvider {
    fn id(&self) -> &'static str {
        "path_command"
    }

    fn applies(&self, context: &CompletionContext) -> bool {
        crate::providers::executable_position_open(context)
            && (crate::providers::command_position_open(context)
                || self.executable_slot_owner_available(context))
    }

    fn complete(&self, context: &CompletionContext) -> ProviderOutput {
        self.complete_cancellable(context, &mut || false)
    }

    fn complete_cancellable(
        &self,
        context: &CompletionContext,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> ProviderOutput {
        if !self.applies(context) {
            return ProviderOutput::default();
        }
        let command_slot = crate::providers::command_position_open(context);
        let symbol_query = crate::providers::shell_symbol_argument_position(context);
        let resolution = crate::providers::command_resolution_kind(context);
        let path_allowed =
            !command_slot || resolution != crate::parser::EffectiveCommandKind::Builtin;
        let shell_name_allowed = symbol_query
            || (command_slot && resolution != crate::parser::EffectiveCommandKind::External);
        let query = context.parsed.current_prefix.as_str();
        let folded_query = query.to_lowercase();
        let path = self.commands.snapshot();
        let mut names = if path_allowed {
            path.prefix_names(&folded_query)
                .map(str::to_owned)
                .collect()
        } else {
            Vec::new()
        };
        if shell_name_allowed {
            names.extend(
                crate::providers::shell_builtins_and_keywords(context.shell)
                    .iter()
                    .copied()
                    .filter(|name| {
                        if symbol_query {
                            true
                        } else if resolution == crate::parser::EffectiveCommandKind::Shell {
                            crate::providers::is_shell_callable(context.shell, name)
                        } else {
                            crate::providers::is_shell_builtin(context.shell, name)
                        }
                    })
                    .filter(|name| name.starts_with(&folded_query))
                    .map(str::to_owned),
            );
        }
        let corepack_dispatch = context.command() == Some("corepack")
            && path.contains("corepack")
            && resolution != crate::parser::EffectiveCommandKind::Builtin;
        if corepack_dispatch && !query.is_empty() {
            names.extend(
                crate::providers::MANAGERS
                    .iter()
                    .filter(|manager| manager.name.starts_with(&folded_query))
                    .map(|manager| manager.name.to_owned()),
            );
        }
        names.sort_unstable();
        names.dedup();
        names.retain(|name| crate::providers::path_executable_name_allowed(context, name));
        // Names are already lexicographic. For prefix matches the only
        // remaining quality difference is the (capped) folded byte length.
        if !query.is_empty() {
            names.sort_by_cached_key(|name| {
                (name.to_lowercase().len() - folded_query.len()).min(200)
            });
        }
        let candidates = names
            .into_iter()
            .take_while(|_| !cancelled())
            .map(|name| {
                let on_path = path_allowed && path.contains(&name);
                let builtin =
                    shell_name_allowed && crate::providers::is_shell_builtin(context.shell, &name);
                let shell_command = shell_name_allowed
                    && crate::providers::is_shell_callable(context.shell, &name)
                    && !builtin;
                let keyword = symbol_query
                    && crate::providers::is_shell_builtin_or_keyword(context.shell, &name)
                    && !crate::providers::is_shell_callable(context.shell, &name);
                let replacement = crate::parser::escape_for_shell(
                    &name,
                    crate::parser::QuoteContext::Unquoted,
                    context.shell,
                );
                let resulting = crate::parser::apply_edit(
                    &context.buffer.text,
                    context.parsed.replacement.clone(),
                    &replacement,
                )
                .unwrap_or_else(|_| replacement.clone());
                let display = if command_slot {
                    name.clone()
                } else {
                    resulting.clone()
                };
                Candidate::new(
                    context.query_id,
                    display,
                    if builtin {
                        "Shell 内建命令"
                    } else if shell_command {
                        "Shell 标准命令或函数"
                    } else if keyword {
                        "Shell 保留字"
                    } else if on_path {
                        "PATH 中的可执行命令"
                    } else {
                        "Hokan 支持的 Node 包管理器"
                    },
                    Some(TextEdit {
                        range: context.parsed.replacement.clone(),
                        replacement,
                        cursor_after: CursorPlacement::End,
                    }),
                    CandidateAction::Insert,
                    CandidateSource::PathCommand,
                    CandidateKind::Command,
                    Completeness::Runnable,
                    crate::safety::classify_command(&resulting).level,
                    if builtin {
                        format!("builtin:{name}")
                    } else if shell_command {
                        format!("shell:{name}")
                    } else if keyword {
                        format!("keyword:{name}")
                    } else if on_path {
                        format!("path:{name}")
                    } else {
                        format!("manager:{name}")
                    },
                )
            })
            .collect();
        ProviderOutput {
            candidates,
            diagnostics: Vec::new(),
        }
    }
}

impl PathCommandProvider {
    fn executable_slot_owner_available(&self, context: &CompletionContext) -> bool {
        let Some(command) = context.command() else {
            return false;
        };
        crate::providers::is_shell_callable(context.shell, command)
            || crate::providers::resolved_executable_path(context, &self.commands).is_some()
    }
}

#[cfg(test)]
mod tests;
