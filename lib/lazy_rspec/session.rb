# frozen_string_literal: true

require "lazy_rspec"
require "lazy_rspec/wire"

module LazyRspec
  # The runner's side of its conversation with the tracing supervisor.
  #
  # The two exchange files in a private run directory. A marker probe tells
  # the supervisor a file is ready; the probe does not return until the
  # supervisor has acted on it, so each exchange is a synchronous call.
  class Session
    def self.current
      dir = ENV["LAZY_RSPEC_RUN_DIR"]
      dir && File.directory?(dir) ? new(dir) : nil
    end

    # A result may have been recorded in a checkout at another path, on
    # another machine. Point the absolute paths it mentions, in backtraces
    # and example metadata, at this checkout.
    def self.rebase(value, from, to)
      return value if from.empty? || from == to

      pattern = %r{#{Regexp.escape(from)}(?=[/:]|\z)}
      rewrite = lambda do |v|
        case v
        when String then v.include?(from) ? v.gsub(pattern) { to } : v
        when Array then v.map(&rewrite)
        when Hash then v.transform_values(&rewrite)
        else v
        end
      end
      rewrite.call(value)
    end

    def initialize(dir)
      @dir = dir
    end

    # Ask which spec files can be skipped. Returns a hash from label to the
    # cached frames of every file whose recorded inputs are unchanged.
    def plan(labels, uncacheable_reason)
      labels = labels.reject { |label| label.match?(/[\t\n]/) }
      lines = [
        "ruby\t#{RUBY_DESCRIPTION}",
        "wire\t#{Wire::VERSION}"
      ]
      lines << "uncacheable\t#{uncacheable_reason}" if uncacheable_reason
      lines.concat(labels.map { |label| "file\t#{label}" })
      File.binwrite(File.join(@dir, "plan-request"), lines.join("\n") << "\n")
      LazyRspec.mark("plan")

      response = File.binread(File.join(@dir, "plan-response")).split("\n")
      labels.zip(response).each_with_object({}) do |(label, line), cached|
        kind, path = line.to_s.split("\t", 2)
        next unless kind == "hit" && path

        frames = load_frames(path)
        cached[label] = frames if frames
      end
    rescue SystemCallError
      {}
    end

    # Hand a finished spec file's outcome to the supervisor. It is collected
    # when the file's scope ends.
    def record(label, passed, frames)
      header = "#{passed ? 'passed' : 'failed'}\n#{label}\n".b
      payload = { root: Dir.pwd, frames: frames }
      File.binwrite(File.join(@dir, "result"), header << Marshal.dump(payload))
    rescue SystemCallError, TypeError
      nil
    end

    private

    # A cached result that cannot be read is simply a miss.
    def load_frames(path)
      payload = Marshal.load(File.binread(path)) # rubocop:disable Security/MarshalLoad -- our own cache
      return nil unless payload.is_a?(Hash) && payload[:frames].is_a?(Array)

      Session.rebase(payload[:frames], payload[:root].to_s, Dir.pwd)
    rescue SystemCallError, TypeError, ArgumentError
      nil
    end
  end
end
