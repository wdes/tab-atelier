// SPDX-License-Identifier: MPL-2.0

//! Stages the generated `OpenAPI` document under its versioned name for the
//! kiosk package's docs. The identity include is the same one every binary in
//! the workspace uses, so the file name names the commit it was built from.

include!("../../build-identity.rs");

fn main() {
    emit_build_hash("../../.git/logs/HEAD");
    install_openapi_doc("../../assets/openapi.yaml", "../../dist/openapi");
}
