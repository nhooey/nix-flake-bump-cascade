{
  description = "Standalone sub-flake with its own checks";

  outputs = { self }: { checks.smoke = self; };
}
