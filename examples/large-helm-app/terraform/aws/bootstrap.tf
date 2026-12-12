resource "random_password" "app" {
  length  = 32
  special = false
}

resource "kubernetes_secret_v1" "app" {
  metadata {
    namespace = kubernetes_namespace_v1.app.metadata[0].name
    name      = "acme-postgres"
  }
  data = { password = random_password.app.result }
}

resource "kubernetes_namespace_v1" "bootstrap" {
  metadata {
    name = "db-bootstrap"
  }
  depends_on = [kubernetes_namespace_v1.app]
}

resource "kubernetes_secret_v1" "bootstrap" {
  metadata {
    namespace = kubernetes_namespace_v1.bootstrap.metadata[0].name
    name      = "postgres"
  }
  data_wo = {
    PGPASSWORD   = local.admin_password
    APP_PASSWORD = random_password.app.result
  }
  data_wo_revision = 1
}

resource "kubernetes_job_v1" "bootstrap" {
  metadata {
    name      = "prepare-postgres"
    namespace = kubernetes_namespace_v1.bootstrap.metadata[0].name
  }
  spec {
    backoff_limit = 3
    template {
      metadata {}
      spec {
        automount_service_account_token = false
        restart_policy                  = "Never"
        container {
          name    = "psql"
          image   = "postgres:16-alpine"
          command = ["sh", "-ec", file("${path.module}/prepare.sh")]
          env_from {
            secret_ref {
              name = kubernetes_secret_v1.bootstrap.metadata[0].name
            }
          }
          env {
            name  = "PGHOST"
            value = local.db_host
          }
          env {
            name  = "RDS_CA"
            value = local.db_ca
          }
          security_context {
            run_as_user                = 70
            run_as_non_root            = true
            allow_privilege_escalation = false
            capabilities {
              drop = ["ALL"]
            }
          }
        }
      }
    }
  }
  wait_for_completion = true
  lifecycle {
    replace_triggered_by = [kubernetes_secret_v1.bootstrap]
  }
}
