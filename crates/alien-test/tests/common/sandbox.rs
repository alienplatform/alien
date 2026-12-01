//! Checks for the `sandbox-session` app: a command run in a session of a source-built Live
//! sandbox, and, on AWS, where the image-build bundle lives.

use std::io::Read;
use std::time::Duration;

use alien_aws_clients::iam::{IamApi, IamClient};
use alien_aws_clients::s3::{GetObjectRequest, S3Api, S3Client};
use alien_aws_clients::AwsCredentialProvider;
use alien_core::sandbox_build_role::SANDBOX_BUNDLE_STORAGE_ID;
use alien_core::{AwsClientConfig, AwsCredentials, Platform, StackState, StorageOutputs};
use alien_test::config::TestConfig;
use alien_test::TestContext;
use anyhow::{bail, ensure, Context};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunResponse {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Calls the app's `/run` endpoint, which opens a sandbox session, reads the image's marker file
/// and ends the session, and checks that it ran in the image built from `sandbox/Dockerfile`.
pub async fn check_session_runs_a_command(ctx: &TestContext) -> anyhow::Result<()> {
    let url = ctx
        .deployment
        .url
        .as_deref()
        .context("the deployment has no public URL")?;
    let response = reqwest::Client::new()
        .post(format!("{}/run", url.trim_end_matches('/')))
        .bearer_auth(&ctx.deployment.id)
        // A cold MicroVM restore is seconds; the Lambda itself allows five minutes.
        .timeout(Duration::from_secs(300))
        .send()
        .await
        .context("POST /run")?;
    let status = response.status();
    let body = response.text().await.context("read /run response")?;
    ensure!(status.is_success(), "/run answered {status}: {body}");
    let run: RunResponse =
        serde_json::from_str(&body).with_context(|| format!("parse /run response: {body}"))?;
    ensure!(
        run.exit_code == Some(0),
        "the command exited {:?}: {}",
        run.exit_code,
        run.stderr
    );
    ensure!(
        run.stdout.trim() == "sandbox-session v1",
        "the session did not run the released image: {:?}",
        run.stdout
    );
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EnvironmentResponse {
    defaults: RunResponse,
    caller_home: RunResponse,
}

/// Calls the app's `/environment` endpoint, which runs a shell in a session that prints its uid,
/// `HOME` and `USER` and creates a directory under `HOME`. A command gets the home and name of the
/// account it runs as, and a `HOME` the caller passes wins. The sandbox is layered with the agent
/// released at this workspace's version unless `ALIEN_TEST_SANDBOX_AGENT_IMAGE` names another.
pub async fn check_session_environment(ctx: &TestContext) -> anyhow::Result<()> {
    let url = ctx
        .deployment
        .url
        .as_deref()
        .context("the deployment has no public URL")?;
    let response = reqwest::Client::new()
        .post(format!("{}/environment", url.trim_end_matches('/')))
        .bearer_auth(&ctx.deployment.id)
        .timeout(Duration::from_secs(300))
        .send()
        .await
        .context("POST /environment")?;
    let status = response.status();
    let body = response
        .text()
        .await
        .context("read /environment response")?;
    ensure!(
        status.is_success(),
        "/environment answered {status}: {body}"
    );
    let environment: EnvironmentResponse = serde_json::from_str(&body)
        .with_context(|| format!("parse /environment response: {body}"))?;

    // The exec account the sandbox package adds, with the session root as its home.
    let defaults = &environment.defaults;
    ensure!(
        defaults.exit_code == Some(0)
            && defaults.stdout == "uid=60000\nHOME=/sandbox\nUSER=sandbox\nwritable\n",
        "a command did not get its account's HOME and USER: {defaults:?}"
    );
    let caller = &environment.caller_home;
    ensure!(
        caller.exit_code == Some(0)
            && caller.stdout == "uid=60000\nHOME=/sandbox/caller-home\nUSER=sandbox\nwritable\n",
        "a HOME the caller passed did not win: {caller:?}"
    );
    Ok(())
}

/// The bucket the deployment's Storage `storage_id` was created as, from its stack state.
async fn storage_bucket(ctx: &TestContext, storage_id: &str) -> anyhow::Result<String> {
    let response = ctx
        .deployment
        .manager()
        .client()
        .get_deployment()
        .id(&ctx.deployment.id)
        .send()
        .await
        .map_err(|error| anyhow::anyhow!("get_deployment failed: {error}"))?;
    let state: StackState = serde_json::from_value(
        response
            .into_inner()
            .stack_state
            .context("deployment is missing stack_state")?,
    )
    .context("failed to parse stack_state")?;
    Ok(state
        .get_resource_outputs::<StorageOutputs>(storage_id)
        .with_context(|| format!("the deployment has no Storage '{storage_id}'"))?
        .bucket_name
        .clone())
}

#[derive(Debug, Deserialize)]
struct WriteResponse {
    written: bool,
    code: Option<String>,
}

/// Asks the Worker to write an object with its own credentials.
async fn workload_write(
    ctx: &TestContext,
    bucket: &str,
    key: &str,
) -> anyhow::Result<WriteResponse> {
    let url = ctx
        .deployment
        .url
        .as_deref()
        .context("the deployment has no public URL")?;
    let response = reqwest::Client::new()
        .post(format!("{}/write-object", url.trim_end_matches('/')))
        .bearer_auth(&ctx.deployment.id)
        .json(&serde_json::json!({ "bucket": bucket, "key": key }))
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .context("POST /write-object")?;
    let status = response.status();
    let body = response
        .text()
        .await
        .context("read /write-object response")?;
    ensure!(
        status.is_success(),
        "/write-object answered {status}: {body}"
    );
    serde_json::from_str(&body).with_context(|| format!("parse /write-object response: {body}"))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RewriteResponse {
    rewritten: bool,
    code: Option<String>,
    caller_arn: Option<String>,
}

/// Asks the Worker to read a bucket's policy and write it back unchanged with its own credentials.
async fn workload_rewrite_policy(
    ctx: &TestContext,
    bucket: &str,
) -> anyhow::Result<RewriteResponse> {
    workload_post(ctx, "/rewrite-bucket-policy", bucket).await
}

#[derive(Debug, Deserialize)]
struct DeleteResponse {
    deleted: bool,
    code: Option<String>,
}

/// Asks the Worker to delete a bucket with its own credentials.
async fn workload_delete_bucket(ctx: &TestContext, bucket: &str) -> anyhow::Result<DeleteResponse> {
    workload_post(ctx, "/delete-bucket", bucket).await
}

/// Posts `{ bucket }` to one of the Worker's bucket probes, authorized by the deployment id.
async fn workload_post<T: serde::de::DeserializeOwned>(
    ctx: &TestContext,
    path: &str,
    bucket: &str,
) -> anyhow::Result<T> {
    let url = ctx
        .deployment
        .url
        .as_deref()
        .context("the deployment has no public URL")?;
    let response = reqwest::Client::new()
        .post(format!("{}{path}", url.trim_end_matches('/')))
        .bearer_auth(&ctx.deployment.id)
        .json(&serde_json::json!({ "bucket": bucket }))
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .with_context(|| format!("POST {path}"))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .with_context(|| format!("read {path} response"))?;
    ensure!(status.is_success(), "{path} answered {status}: {body}");
    serde_json::from_str(&body).with_context(|| format!("parse {path} response: {body}"))
}

/// A bundle decides what a sandbox runs, so only the deployment's management role may write one.
/// The Worker holds a stack-wide storage write grant: it writes the ordinary bucket, and is refused
/// on the bundle bucket.
pub async fn check_workload_cannot_write_bundles(ctx: &TestContext) -> anyhow::Result<()> {
    if ctx.platform != Platform::Aws {
        return Ok(());
    }
    let uploads = storage_bucket(ctx, "uploads").await?;
    let control = workload_write(ctx, &uploads, "probe/workload.txt").await?;
    ensure!(
        control.written,
        "the Worker's stack-wide grant should write '{uploads}': {:?}",
        control.code
    );
    let bundles = storage_bucket(ctx, SANDBOX_BUNDLE_STORAGE_ID).await?;

    // The same Worker also holds stack-wide storage provision: it may rewrite its own bucket's
    // policy, and must not be able to lift the bundle bucket's write guard.
    let control = workload_rewrite_policy(ctx, &uploads).await?;
    let role = control
        .caller_arn
        .as_deref()
        .and_then(|arn| arn.split('/').nth(1))
        .with_context(|| format!("the Worker did not report its role: {control:?}"))?;
    let bounded = target_iam()
        .await?
        .get_role(role)
        .await
        .map_err(|error| anyhow::anyhow!("GetRole {role}: {error}"))?
        .get_role_result
        .role
        .permissions_boundary
        .is_some();
    // A role the management identity writes carries the deployment's permissions boundary, which
    // refuses bucket-policy writes to every such role. Only that excuses the control.
    ensure!(
        control.rewritten || (bounded && control.code.as_deref() == Some("AccessDenied")),
        "the Worker's stack-wide provision grant should rewrite '{uploads}' policy unless a \
         permissions boundary refuses it: {control:?}"
    );
    let attempt = workload_rewrite_policy(ctx, &bundles).await?;
    ensure!(
        !attempt.rewritten && attempt.code.as_deref() == Some("AccessDenied"),
        "the Worker must not rewrite the bundle bucket's policy '{bundles}', got {attempt:?}"
    );

    // Deleting the bundle bucket and creating one of the same name would drop its write guard.
    // Both buckets hold an object, so a delete the grant allows is refused as BucketNotEmpty and
    // removes nothing; only a Deny answers AccessDenied.
    let control = workload_delete_bucket(ctx, &uploads).await?;
    ensure!(
        !control.deleted
            && (control.code.as_deref() == Some("BucketNotEmpty")
                || (bounded && control.code.as_deref() == Some("AccessDenied"))),
        "the Worker's stack-wide provision grant should reach '{uploads}' (BucketNotEmpty) \
         unless a permissions boundary refuses it: {control:?}"
    );
    let attempt = workload_delete_bucket(ctx, &bundles).await?;
    ensure!(
        !attempt.deleted && attempt.code.as_deref() == Some("AccessDenied"),
        "the Worker must not delete the bundle bucket '{bundles}', got {attempt:?}"
    );

    let attempt =
        workload_write(ctx, &bundles, "sandbox-bundle/agents/workload/bundle.zip").await?;
    ensure!(
        !attempt.written && attempt.code.as_deref() == Some("AccessDenied"),
        "the Worker must be refused on the bundle bucket '{bundles}', got {attempt:?}"
    );
    Ok(())
}

/// On AWS the controller renders the bundle into the deployment's bundle Storage, in the
/// deployment's own account, and the bundle builds `FROM` the release's image in the manager's
/// registry. Reads the bucket with the target account's credentials, which is where it must be.
///
/// Returns the bucket's name.
pub async fn check_bundle_in_deployment_bucket(ctx: &TestContext) -> anyhow::Result<String> {
    let config = TestConfig::from_env();
    let management = config
        .aws_mgmt
        .as_ref()
        .context("AWS management credentials are required")?;
    let management_account = management
        .account_id
        .as_deref()
        .context("AWS_MANAGEMENT_ACCOUNT_ID is required")?;
    let s3 = target_s3().await?;

    let bucket = storage_bucket(ctx, SANDBOX_BUNDLE_STORAGE_ID).await?;
    let listed = s3
        .list_objects_v2(&bucket, Some("sandbox-bundle/agents/".to_string()), None)
        .await
        .map_err(|error| anyhow::anyhow!("list {bucket}: {error}"))?;
    let [object] = listed.contents.as_slice() else {
        bail!(
            "expected exactly one bundle in {bucket}, found {:?}",
            listed.contents.iter().map(|o| &o.key).collect::<Vec<_>>()
        );
    };
    let zip = s3
        .get_object(&GetObjectRequest {
            bucket: bucket.clone(),
            key: object.key.clone(),
            version_id: None,
            range: None,
        })
        .await
        .map_err(|error| anyhow::anyhow!("get {bucket}/{}: {error}", object.key))?
        .body;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip)).context("bundle is a zip")?;
    let mut dockerfile = String::new();
    archive
        .by_name("Dockerfile")
        .context("the bundle holds a Dockerfile at its root")?
        .read_to_string(&mut dockerfile)
        .context("read Dockerfile")?;
    let from = dockerfile
        .trim()
        .strip_prefix("FROM ")
        .with_context(|| format!("the Dockerfile is one FROM line: {dockerfile:?}"))?;
    ensure!(
        !from.contains(char::is_whitespace)
            && from.starts_with(&format!("{management_account}.dkr.ecr."))
            && from.contains("@sha256:"),
        "the bundle must build from the release's digest-pinned image in the manager's registry: \
         {dockerfile:?}"
    );
    Ok(bucket)
}

/// After teardown no bundle bucket is left: Terraform deletes it with the module, and
/// CloudFormation keeps it like the stack's other buckets, for the cleanup that removes those.
pub async fn check_bundle_bucket_deleted(bucket: &str) -> anyhow::Result<()> {
    match target_s3().await?.head_bucket(bucket).await {
        Err(error) if error.code == "REMOTE_RESOURCE_NOT_FOUND" => {
            tracing::info!(%bucket, "sandbox bundle bucket gone after teardown");
            Ok(())
        }
        Ok(()) => bail!("the sandbox bundle bucket '{bucket}' outlived the deployment"),
        Err(error) => bail!("HeadBucket '{bucket}' failed: {error}"),
    }
}

/// An IAM client with the target account's credentials.
pub async fn target_iam() -> anyhow::Result<IamClient> {
    let config = TestConfig::from_env();
    let target = config
        .aws_target
        .as_ref()
        .context("AWS target credentials are required")?;
    Ok(IamClient::new(
        reqwest::Client::new(),
        AwsCredentialProvider::from_config(AwsClientConfig {
            account_id: target.account_id.clone().unwrap_or_default(),
            region: target.region.clone(),
            credentials: AwsCredentials::AccessKeys {
                access_key_id: target.access_key_id.clone(),
                secret_access_key: target.secret_access_key.clone(),
                session_token: target.session_token.clone(),
            },
            service_overrides: None,
        })
        .await
        .map_err(|error| anyhow::anyhow!("target IAM credentials: {error}"))?,
    ))
}

/// An S3 client with the target account's credentials.
async fn target_s3() -> anyhow::Result<S3Client> {
    let config = TestConfig::from_env();
    let target = config
        .aws_target
        .as_ref()
        .context("AWS target credentials are required")?;
    Ok(S3Client::new(
        reqwest::Client::new(),
        AwsCredentialProvider::from_config(AwsClientConfig {
            account_id: target.account_id.clone().unwrap_or_default(),
            region: target.region.clone(),
            credentials: AwsCredentials::AccessKeys {
                access_key_id: target.access_key_id.clone(),
                secret_access_key: target.secret_access_key.clone(),
                session_token: target.session_token.clone(),
            },
            service_overrides: None,
        })
        .await
        .map_err(|error| anyhow::anyhow!("target S3 credentials: {error}"))?,
    ))
}

/// Resolves the deployment's remotely published sandbox, opens a session and drives a shell loop
/// over stdin: two writes, each answered before the next, then end of input and a clean exit.
/// The program is fixed; the check ends the session however it goes.
pub async fn check_remote_interactive_command(
    deployment: &alien_test::TestDeployment,
    platform: Platform,
) -> anyhow::Result<()> {
    use alien_bindings::traits::{CommandOutput, CreateSandboxRequest, RunCommandRequest};
    use futures::StreamExt;

    let discovery = super::remote_bindings::DiscoveryServer::start(deployment, platform).await?;
    let bindings = alien_bindings::RemoteBindings::for_deployment(
        &deployment.id,
        &deployment.token,
        Some(&discovery.url),
    )
    .await
    .context("discover assigned manager for remote bindings")?;
    let sandbox = bindings
        .sandbox("agents")
        .await
        .context("resolve the remote sandbox")?;

    let capabilities = sandbox.capabilities();
    eprintln!("capabilities: {capabilities:?}");
    ensure!(
        capabilities.interactive_commands,
        "the capability table does not report interactiveCommands: {capabilities:?}"
    );

    let created = sandbox
        .create(CreateSandboxRequest::default())
        .await
        .context("create a sandbox session")?;
    eprintln!("sandbox session {}", created.sandbox_id);
    let outcome = async {
        let mut command = sandbox
            .run_interactive(
                &created.sandbox_id,
                RunCommandRequest {
                    command: "sh".into(),
                    args: vec![
                        "-c".into(),
                        "while read -r line; do echo \"echo:$line\"; done".into(),
                    ],
                    cwd: None,
                    env: Default::default(),
                    timeout: Duration::from_secs(120),
                },
            )
            .await
            .context("start the interactive command")?;
        let mut replies = String::new();
        let mut exit = None;
        for (line, want) in [("first\n", "echo:first\n"), ("second\n", "echo:second\n")] {
            command
                .input
                .write(line.as_bytes())
                .await
                .context("write stdin")?;
            let started = std::time::Instant::now();
            while !replies.ends_with(want) {
                ensure!(
                    started.elapsed() < Duration::from_secs(60),
                    "no reply to {line:?}: {replies:?}"
                );
                match tokio::time::timeout(Duration::from_secs(60), command.output.next())
                    .await
                    .context("wait for output")?
                {
                    Some(Ok(CommandOutput::Stdout { data, .. })) => {
                        replies.push_str(&String::from_utf8_lossy(&data))
                    }
                    Some(Ok(CommandOutput::Stderr { data, .. })) => {
                        eprintln!("stderr: {}", String::from_utf8_lossy(&data))
                    }
                    Some(Ok(other)) => {
                        exit = Some(other);
                        break;
                    }
                    Some(Err(error)) => return Err(anyhow::anyhow!("{error:?}")),
                    None => break,
                }
            }
        }
        command.input.close_stdin().await.context("close stdin")?;
        while exit.is_none() {
            match tokio::time::timeout(Duration::from_secs(60), command.output.next())
                .await
                .context("wait for exit")?
            {
                Some(Ok(CommandOutput::Stdout { data, .. })) => {
                    replies.push_str(&String::from_utf8_lossy(&data))
                }
                Some(Ok(CommandOutput::Stderr { .. })) => {}
                Some(Ok(other)) => exit = Some(other),
                Some(Err(error)) => return Err(anyhow::anyhow!("{error:?}")),
                None => break,
            }
        }
        eprintln!("replies {replies:?} exit {exit:?}");
        ensure!(
            replies == "echo:first\necho:second\n",
            "unexpected replies {replies:?}"
        );
        ensure!(
            matches!(exit, Some(CommandOutput::Exit { code: 0, .. })),
            "the command did not exit cleanly: {exit:?}"
        );
        Ok(())
    }
    .await;
    let ended = sandbox.terminate(&created.sandbox_id).await;
    outcome?;
    ended.context("terminate the session")
}

/// A deployed GCP sandbox, checked at the cloud: its template is ACTIVE and runs from an image in
/// the deployment's own project pinned by digest, and a session cut from it runs a command in the
/// image built from `sandbox/Dockerfile`.
///
/// Drives the Agent Platform provider with the target credentials: a remote sandbox binding needs
/// a kind-scoped capability that only the hosted platform issues.
pub async fn check_gcp_template_runs_a_command(
    target_project: &str,
    region: &str,
    credentials_json: &str,
    engine_display_prefix: &str,
    expected_marker: &str,
) -> anyhow::Result<String> {
    use alien_bindings::providers::sandbox::gcp_agent_platform::GcpAgentPlatformSandbox;
    use alien_bindings::traits::{
        CommandOutput, CreateSandboxRequest, RunCommandRequest, Sandbox, SandboxState,
    };
    use alien_core::{GcpClientConfig, GcpCredentials};
    use alien_gcp_clients::gcp::agent_platform::{AgentPlatformApi, AgentPlatformClient};
    use futures::StreamExt;

    let config = GcpClientConfig {
        project_id: target_project.to_string(),
        region: region.to_string(),
        credentials: GcpCredentials::ServiceAccountKey {
            json: credentials_json.to_string(),
        },
        service_overrides: None,
        project_number: None,
    };
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(90))
        .build()?;
    let client = std::sync::Arc::new(AgentPlatformClient::new(http, config));

    let engine = client
        .list_engines()
        .await
        .context("list engines")?
        .into_iter()
        .find(|engine| {
            engine
                .display_name
                .as_deref()
                .is_some_and(|name| name.starts_with(engine_display_prefix))
        })
        .and_then(|engine| engine.name)
        .context("the deployment's engine is not listed")?;
    let engine_id = engine.rsplit('/').next().unwrap_or(&engine).to_string();
    // A replaced template stays listed, state DELETED, for a while; only live ones count.
    let templates: Vec<_> = client
        .list_templates(&engine_id)
        .await
        .context("list templates")?
        .into_iter()
        .filter(|template| {
            !format!("{:?}", template.state)
                .to_uppercase()
                .contains("DELETED")
        })
        .collect();
    ensure!(
        templates.len() == 1,
        "expected one template, found {}",
        templates.len()
    );
    let template = &templates[0];
    let image = template
        .custom_container_environment
        .as_ref()
        .and_then(|env| env.custom_container_spec.as_ref())
        .map(|spec| spec.image_uri.clone())
        .context("the template has no image")?;
    eprintln!("template state {:?}, image {image}", template.state);
    ensure!(
        image.contains(&format!("/{target_project}/")) && image.contains("@sha256:"),
        "the template does not run from a digest-pinned image in the deployment's project: {image}"
    );

    let provider = GcpAgentPlatformSandbox::new(
        client.clone(),
        engine.clone(),
        template.name.clone().context("template has no name")?,
        Some(900),
    );
    let created = provider
        .create(CreateSandboxRequest::default())
        .await
        .context("create a sandbox session")?;
    ensure!(
        created.state == SandboxState::Running,
        "state {:?}",
        created.state
    );
    let outcome = async {
        let mut stream = provider
            .run_command(
                &created.sandbox_id,
                RunCommandRequest {
                    command: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        "head -n 2 /etc/os-release; cat /etc/sandbox-remote-version".into(),
                    ],
                    cwd: None,
                    env: Default::default(),
                    timeout: Duration::from_secs(60),
                },
            )
            .await
            .context("start the command")?;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut exit = None;
        while let Some(frame) = stream.next().await {
            match frame.context("decode a frame")? {
                CommandOutput::Stdout { data, .. } => stdout.extend_from_slice(&data),
                CommandOutput::Stderr { data, .. } => stderr.extend_from_slice(&data),
                CommandOutput::Exit { code, .. } => exit = Some(code),
            }
        }
        let out = String::from_utf8_lossy(&stdout).trim().to_string();
        ensure!(
            exit == Some(0),
            "exit {exit:?}, stdout {out:?}, stderr {:?}",
            String::from_utf8_lossy(&stderr)
        );
        ensure!(out.ends_with(expected_marker), "unexpected output {out:?}");
        eprintln!("exec output: {out}");
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let _ = provider.terminate(&created.sandbox_id).await;
    outcome?;
    Ok(image)
}
