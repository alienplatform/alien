data "kubernetes_secret_v1" "pull" {
  metadata {
    name      = "${var.chart}-pull"
    namespace = kubernetes_namespace_v1.app.metadata[0].name
  }
  depends_on = [kubernetes_namespace_v1.app]
}

locals {
  host = split("/", var.registry)[0]
  pull = try(jsondecode(data.kubernetes_secret_v1.pull.data[".dockerconfigjson"]).auths[local.host], null)
}

provider "helm" {
  kubernetes = {
    host                   = local.endpoint
    cluster_ca_certificate = local.ca
    exec                   = local.auth
  }
  # Helm logs in once per host. The release supplies setup credentials on the first plan,
  # when the cluster does not exist. On later plans this login runs first.
  registries = local.pull == null ? [] : [{
    url      = "oci://${local.host}"
    username = local.pull.username
    password = local.pull.password
  }]
}

# The StatefulSet reuses a claim with this name and leaves it behind on uninstall.
resource "kubernetes_persistent_volume_claim_v1" "rabbitmq" {
  metadata {
    name      = "data-${var.chart}-rabbitmq-0"
    namespace = kubernetes_namespace_v1.app.metadata[0].name
  }
  spec {
    access_modes       = ["ReadWriteOnce"]
    storage_class_name = kubernetes_storage_class_v1.gp3.metadata[0].name
    resources {
      requests = { storage = "1Gi" }
    }
  }
  wait_until_bound = false
  depends_on       = [terraform_data.volumes]
}

locals {
  postgres = {
    external = {
      host     = local.db_host
      database = "acme"
      user     = "acme"
      sslmode  = "verify-full"
    }
    existingSecret = kubernetes_secret_v1.app.metadata[0].name
  }
}

resource "helm_release" "acme" {
  name                = var.chart
  namespace           = kubernetes_namespace_v1.app.metadata[0].name
  repository          = "oci://${var.registry}/charts"
  repository_username = "setup"
  repository_password = var.setup_code
  chart               = var.chart
  values = [yamlencode({
    global   = { caBundle = local.db_ca }
    postgres = local.postgres
  })]
  set_sensitive = [
    { name = "${var.chart}-operator.enrollment.code", value = var.setup_code }
  ]
  depends_on = [kubernetes_job_v1.bootstrap, kubernetes_persistent_volume_claim_v1.rabbitmq]

  lifecycle {
    ignore_changes = [version]
  }
}
