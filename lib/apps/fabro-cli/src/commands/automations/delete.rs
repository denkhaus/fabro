use anyhow::{Result, anyhow};
use fabro_api::types;
use fabro_automation::AutomationId;

use super::{is_not_found, short_revision};
use crate::args::AutomationsDeleteArgs;
use crate::command_context::CommandContext;
use crate::server_client::Client;
use crate::shared::print_json_pretty;

/// Delete an automation definition through the `DELETE /automations/{id}`
/// door. The id-or-name token resolves through the id door first (a valid
/// automation id shape), falling back to an exact unique name match over
/// the listing; the If-Match revision is read from the resolved row right
/// before the delete, so a concurrent replace surfaces as the server's
/// 409 refusal instead of a silent overwrite.
pub(super) async fn delete_command(
    args: &AutomationsDeleteArgs,
    ctx: &CommandContext,
) -> Result<()> {
    let client = ctx.server().await?;
    let printer = ctx.printer();

    let automation = resolve_automation(&client, &args.id_or_name).await?;
    let expected_revision = automation.revision.to_string();
    let id = automation.id.to_string();
    client
        .delete_automation(&id, &expected_revision)
        .await
        .map_err(|err| err.context(format!("deleting automation {id}")))?;

    fabro_util::printerr!(
        printer,
        "Deleted automation {} (name {}, revision {}).",
        id,
        automation.name,
        short_revision(&expected_revision),
    );
    if ctx.json_output() {
        print_json_pretty(&automation)?;
    }
    Ok(())
}

/// Resolves an id-or-name token to one automation. A token that parses as
/// an automation id goes through the id door directly; a 404 there falls
/// back to the name door (an id-shaped token may still be a name). When
/// neither door matches, the original 404 error is preserved so the
/// server's refusal text reaches the user.
async fn resolve_automation(client: &Client, token: &str) -> Result<types::Automation> {
    if AutomationId::new(token).is_ok() {
        match client.retrieve_automation(token).await {
            Ok(automation) => return Ok(automation),
            Err(err) if is_not_found(&err) => {
                return match unique_name_match(client, token).await? {
                    Some(automation) => Ok(automation),
                    None => Err(err.context(format!("no automation with id or name '{token}'"))),
                };
            }
            Err(err) => return Err(err),
        }
    }

    match unique_name_match(client, token).await? {
        Some(automation) => Ok(automation),
        None => Err(anyhow!("no automation with id or name '{token}'")),
    }
}

/// The unique automation whose name equals the token exactly, or `None`
/// when no row carries it. Ambiguous names refuse instead of guessing.
async fn unique_name_match(client: &Client, token: &str) -> Result<Option<types::Automation>> {
    let automations = client.list_automations().await?;
    let matches: Vec<types::Automation> = automations
        .into_iter()
        .filter(|automation| automation.name == token)
        .collect();
    match matches.as_slice() {
        [] => Ok(None),
        [automation] => Ok(Some(automation.clone())),
        many => Err(anyhow!(
            "automation name '{token}' is ambiguous: matches {}",
            many.iter()
                .map(|automation| automation.id.to_string())
                .collect::<Vec<_>>()
                .join(", "),
        )),
    }
}
