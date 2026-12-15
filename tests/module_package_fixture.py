"""Write source-package fixtures without using the parser under test."""
import json


def write_package(root, identity, *, component_name, version, slot="tool", exports=None):
    component = root / "components" / component_name
    component.mkdir(parents=True)
    (component / "Cargo.toml").write_text(
        f'[package]\nname = "proteus-{identity}-module"\nversion = "{version}"\n'
        f'[package.metadata.proteus]\nid = "{identity}"\nimplementation = "{slot}/{identity}"\n')
    (component / "exports.json").write_text(json.dumps(exports or {slot: [identity]}))
    (root / slot / identity).mkdir(parents=True)
    return component
