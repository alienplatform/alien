terraform {
  required_providers {
    google = {
      source                = "hashicorp/google"
      version               = "~> 5.0"
      configuration_aliases = [google.management, google.target]
    }
    random = { source = "hashicorp/random", version = "~> 3.0" }
    time   = { source = "hashicorp/time", version = "~> 0.13" }
  }
}

resource "random_id" "suffix" {
  byte_length = 4
}

resource "google_project_service" "target_apis" {
  provider = google.target
  for_each = toset([
    "serviceusage.googleapis.com",
    "cloudquotas.googleapis.com",
    "cloudresourcemanager.googleapis.com",
    "storage.googleapis.com",
    "artifactregistry.googleapis.com",
    "run.googleapis.com",
    "iam.googleapis.com",
    "compute.googleapis.com",
    "cloudbuild.googleapis.com",
    "secretmanager.googleapis.com",
    "pubsub.googleapis.com",
    "firestore.googleapis.com",
    "cloudscheduler.googleapis.com",
    "container.googleapis.com",
  ])
  service            = each.key
  disable_on_destroy = false
}

resource "google_service_account" "target" {
  provider     = google.target
  account_id   = "alien-test-target-${random_id.suffix.hex}"
  display_name = "Alien Test Target ${random_id.suffix.hex}"
}

resource "google_service_account_key" "target" {
  provider           = google.target
  service_account_id = google_service_account.target.name
}

locals {
  target_roles = [
    "roles/run.admin",
    "roles/cloudfunctions.admin",
    "roles/pubsub.admin",
    "roles/storage.admin",
    "roles/iam.serviceAccountAdmin",
    "roles/iam.serviceAccountKeyAdmin",
    "roles/iam.serviceAccountUser",
    "roles/iam.roleAdmin",
    "roles/iam.workloadIdentityPoolAdmin", # GCP setup creates the deployment's own identity pool and provider
    "roles/resourcemanager.projectIamAdmin",
    "roles/cloudkms.admin", # Key setup and key-version lifecycle
    "roles/secretmanager.admin",
    "roles/cloudbuild.builds.editor",
    "roles/datastore.owner",
    "roles/serviceusage.serviceUsageAdmin",
    "roles/compute.admin",
    "roles/container.admin",
    "roles/artifactregistry.admin",
    "roles/cloudscheduler.admin",
  ]

  target_mgmt_roles = [
    "roles/serviceusage.serviceUsageAdmin",
    "roles/iam.serviceAccountAdmin",
    "roles/iam.roleAdmin",
    "roles/resourcemanager.projectIamAdmin",
  ]
}

resource "google_project_iam_member" "target_roles" {
  provider = google.target
  for_each = toset(local.target_roles)
  project  = var.target_project_id
  role     = each.value
  member   = "serviceAccount:${google_service_account.target.email}"
}

resource "google_project_iam_member" "target_provider_container_admin" {
  provider = google.target
  for_each = var.target_provider_email != "" && var.target_provider_email != google_service_account.target.email ? toset([var.target_provider_email]) : toset([])
  project  = var.target_project_id
  role     = "roles/container.admin"
  member   = "serviceAccount:${each.value}"
}

resource "time_sleep" "target_role_propagation" {
  create_duration = "90s"

  triggers = {
    target_provider_email = var.target_provider_email
    target_roles          = sha1(jsonencode(sort(local.target_roles)))
  }

  depends_on = [
    google_project_iam_member.target_roles,
    google_project_iam_member.target_provider_container_admin,
  ]
}

resource "google_project_iam_member" "target_management_access" {
  provider = google.management
  for_each = toset(local.target_mgmt_roles)
  project  = var.management_project_id
  role     = each.value
  member   = "serviceAccount:${google_service_account.target.email}"
}
