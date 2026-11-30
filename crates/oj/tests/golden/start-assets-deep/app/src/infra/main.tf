# A configuration file of a non-web language, read as text.
resource "bucket" "assets" {
  name   = "golden-assets"
  region = "eu-west-1"

  tags = {
    env = "golden"
  }
}
