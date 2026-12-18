"""Strict loader for `helm template` output, shared by scripts/audit.sh.

A missing `---` between two templates merges them into one YAML document.
PyYAML silently keeps the last duplicate key, so the first object vanishes
from the render (the 0.7.1-0.7.89 fresh-install `naslos-openldap-tls` hang).
`load_render` rejects duplicate mapping keys across the whole render.

The error names only the key and its position, never `start_mark` itself: its
string form quotes the source line, which can hold a generated credential.
"""

import yaml


class StrictLoader(yaml.SafeLoader):
    pass


def _no_dup_mapping(loader, node, deep=False):
    seen = set()
    for key_node, _ in node.value:
        key = loader.construct_object(key_node, deep=deep)
        if key in seen:
            mark = key_node.start_mark
            raise AssertionError(
                f"duplicate YAML key {key!r} at line {mark.line + 1}, "
                f"column {mark.column + 1} (missing '---' between templates?)"
            )
        seen.add(key)
    return loader.construct_mapping(node, deep=deep)


StrictLoader.add_constructor(yaml.resolver.BaseResolver.DEFAULT_MAPPING_TAG, _no_dup_mapping)


def load_render(path):
    """Return the non-empty documents of a rendered chart, rejecting duplicate keys."""
    with open(path) as fh:
        return [d for d in yaml.load_all(fh, Loader=StrictLoader) if d]
