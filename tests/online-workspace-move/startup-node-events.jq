# Only project fixed timing keys. In particular, never forward the CSI request,
# target path, handle, arbitrary fields or driver error text to the artifact.
def publish_us:
  (if type=="object" then . else {} end) |
  {get_volume,get_lv_list,prepare_target,detect_filesystem,check_mount,
   wipefs,format_and_mount,mount,chmod,need_resize,resize} |
  with_entries(.value |= (if type=="number" and isfinite and .>=0 and .==floor then . else null end));

(capture("^(?<at>[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(?:\\.[0-9]{1,9})?Z) (?<record>\\{.*\\})$")?) as $line |
($line.record|fromjson?|objects) as $r |
({"entered LV create":"lv_reconcile_entered","starting CreateLV RPC":"lv_rpc_started",
  "completed CreateLV RPC":"lv_rpc_finished","created new LV":"lv_created",
  "NodePublishVolume called":"node_publish_started","NodePublishVolume(fs) succeeded":"node_publish_succeeded"
}[$r.msg // ""] // empty) as $phase |
($volumes[]|select(.node==$node)) as $v |
select(if $phase|startswith("node_publish_") then
  $r.volume_id==$v.handle and (($r.target_path//"")|contains("/pods/"+$v.pod_uid+"/"))
else $r.name==$v.pv or $r.volume_id==$v.handle end) |
{event:"storage_phase",wave:$wave,node:$node,sample:$v.sample,role:$v.role,phase:$phase,at:$line.at} +
(if $diagnostic and $phase=="node_publish_succeeded" then {publish_us:($r.publish_us|publish_us)} else {} end)
