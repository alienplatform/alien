data "http" "rds_ca" {
  url = "https://truststore.pki.rds.amazonaws.com/${var.region}/${var.region}-bundle.pem"
}

ephemeral "aws_secretsmanager_secret_version" "admin" {
  secret_id = module.rds.db_instance_master_user_secret_arn
}

locals {
  db_host        = module.rds.db_instance_address
  db_ca          = data.http.rds_ca.response_body
  admin_password = jsondecode(ephemeral.aws_secretsmanager_secret_version.admin.secret_string).password
}
