# frozen_string_literal: true

require "lazy_rspec/wire"

module LazyRspec
  # Stands in for RSpec's reporter inside a forked child. Instead of driving
  # formatters it sends each event to the parent as a frame.
  class ChildReporter
    attr_reader :non_example_failure

    def initialize(io, configuration, failures_before)
      @io = io
      @configuration = configuration
      @failures = failures_before
      @gids = {}
      @eids = {}
      @next_id = 0
      @non_example_failure = false
    end

    def example_group_started(group)
      gid = @gids[group] = next_id
      send_frame(:group_started, Wire.group(group, gid, @gids[group.superclass]))
    end

    def example_group_finished(group)
      gid = @gids.delete(group)
      send_frame(:group_finished, gid) if gid
    end

    def example_started(example)
      eid = @eids[example] = next_id
      send_frame(:example_started, Wire.example_started(example, eid, @gids[example.example_group]))
    end

    # RSpec calls this once the result is recorded, just before the
    # status-specific callback, so one frame carries the whole outcome.
    def example_finished(example)
      @failures += 1 if example.execution_result.status == :failed
      eid = @eids.delete(example) or return
      send_frame(:example_finished, eid, Wire.example_finished(example))
    end

    def example_passed(_example); end
    def example_failed(_example); end
    def example_pending(_example); end

    def message(text)
      send_frame(:message, text.to_s)
    end

    def deprecation(hash)
      send_frame(:deprecation, Wire.plain_metadata(hash))
    end

    def notify_non_example_exception(exception, context_description)
      @non_example_failure = true
      @configuration.world.non_example_failure = true
      send_frame(:non_example_exception, Wire.exception(exception), context_description.to_s)
    end

    def fail_fast_limit_met?
      limit = @configuration.fail_fast
      return false unless limit

      limit == true ? @failures >= 1 : @failures >= limit
    end

    # `cacheable` is false when the file did not run in full.
    def done(success, cacheable)
      send_frame(:done, success, cacheable)
      @io.flush
    end

    # Formatter-facing reporter methods have nothing to do in a child.
    def register_listener(*); end
    def publish(*); end
    def close_after; yield; end

    def abort_with(msg, exit_status)
      message(msg)
      exit!(exit_status)
    end

    private

    def next_id
      @next_id += 1
    end

    def send_frame(*frame)
      Wire.write(@io, frame)
    end
  end
end
