# The test agent (agent.py) as a unit; tests start it once org.bluez is up.
{ pkgs, ... }:
{
  systemd.services.test-agent = {
    serviceConfig.ExecStart =
      "${pkgs.python3.withPackages (p: [ p.dbus-python p.pygobject3 ])}/bin/python3 ${./agent.py}";
  };
}
