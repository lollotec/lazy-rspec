# frozen_string_literal: true

module LazyRspec
  VERSION = "0.1.1"

  # Paths under this prefix never exist. Probing one is how a process tells
  # the tracing supervisor where a spec file's work begins and ends; without
  # a supervisor the probe is a harmless failed stat.
  MARK_PREFIX = "/.lazy-rspec/mark/"

  def self.mark(kind, label = nil)
    File.exist?([MARK_PREFIX, kind, label && "/#{label}"].join)
    nil
  end
end
