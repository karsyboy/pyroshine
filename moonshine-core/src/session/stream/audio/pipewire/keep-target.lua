-- Leaves an application's stream at the output it plays into when the default
-- output changes. Pyroshine keeps every output of the session and mixes them, and
-- WirePlumber sometimes crosses the channels of a stream that it moves to another
-- speaker layout.

lutils = require ("linking-utils")

SimpleEventHook {
  name = "linking/moonshine-keep-target",
  after = { "linking/find-defined-target",
            "linking/find-default-target",
            "linking/find-best-target",
            "linking/get-filter-from-target" },
  before = "linking/prepare-link",
  interests = {
    EventInterest {
      Constraint { "event.type", "=", "select-target" },
    },
  },
  execute = function (event)
    local _, om, _, _, si_flags = lutils:unwrap_select_target_event (event)
    if si_flags.peer_id == nil or si_flags.has_node_defined_target then
      return
    end
    local peer = om:lookup {
      Constraint { "id", "=", si_flags.peer_id, type = "gobject" },
    }
    if peer then
      event:set_data ("target", peer)
    end
  end
}:register ()
