# frozen_string_literal: true

module LazyRspec
  # Turns RSpec's live objects into plain data that can cross a pipe now and
  # be stored in the result cache later. Everything produced here is built
  # from strings, symbols, numbers, times, arrays and hashes only.
  module Wire
    # Bump when the shape of a frame changes; cached results from another
    # version are then never looked up.
    VERSION = 1
    MAX_CAUSE_DEPTH = 5
    SKIPPED_METADATA = %i[
      execution_result block example_group described_class description_args
      shared_group_inclusion_backtrace parent_example_group
    ].freeze

    module_function

    def write(io, frame)
      data = Marshal.dump(frame)
      io.write([data.bytesize].pack("N"), data)
    end

    # Returns nil at end of stream or on a truncated frame.
    def read(io)
      header = io.read(4)
      return nil unless header && header.bytesize == 4

      size = header.unpack1("N")
      data = io.read(size)
      return nil unless data && data.bytesize == size

      Marshal.load(data) # rubocop:disable Security/MarshalLoad -- our own child
    end

    def group(group, gid, parent_gid)
      {
        gid: gid,
        parent: parent_gid,
        description: group.description.to_s,
        id: group.id,
        described_class: group.described_class&.to_s,
        example_count: group.descendant_filtered_examples.size,
        metadata: plain_metadata(group.metadata)
      }
    end

    def example_started(example, eid, gid)
      {
        eid: eid,
        gid: gid,
        id: example.id,
        location: example.location,
        file_path: example.file_path,
        location_rerun_argument: example.location_rerun_argument,
        shared: Array(example.metadata[:shared_group_inclusion_backtrace]).map do |frame|
          [frame.shared_group_name.to_s, frame.inclusion_location.to_s]
        end,
        metadata: plain_metadata(example.metadata)
      }.merge(descriptions(example))
    end

    def example_finished(example)
      result = example.execution_result
      {
        status: result.status,
        run_time: result.run_time,
        started_at: result.started_at,
        finished_at: result.finished_at,
        pending_message: result.pending_message,
        pending_fixed: result.pending_fixed?,
        exception: exception(result.exception),
        pending_exception: exception(result.pending_exception)
      }.merge(descriptions(example))
    end

    # One-liner examples only learn their description by running, so it is
    # sent at the start and again at the end.
    def descriptions(example)
      { description: example.description.to_s, full_description: example.full_description.to_s }
    end

    def exception(error, depth = 0)
      return nil unless error

      data = {
        class_name: error.class.name.to_s,
        message: message_of(error),
        backtrace: error.backtrace
      }
      if depth < MAX_CAUSE_DEPTH && error.cause && !error.cause.equal?(error)
        data[:cause] = exception(error.cause, depth + 1)
      end
      if RSpec::Core::MultipleExceptionError::InterfaceTag === error
        data[:multiple] = {
          all: error.all_exceptions.map { |e| exception(e, depth + 1) },
          summary: error.summary.to_s,
          count_description: error.exception_count_description.to_s,
          block_label: error.aggregation_block_label&.to_s,
          metadata: plain_metadata(error.aggregation_metadata)
        }
      end
      data
    end

    # Mirrors RSpec's own choice of which message to display.
    def message_of(error)
      text = error.is_a?(SyntaxError) && error.respond_to?(:detailed_message) ? error.detailed_message : error.message
      text.to_s
    rescue Exception => e # rubocop:disable Lint/RescueException
      "A #{error.class} for which `exception.message.to_s` raises #{e.class}."
    end

    def plain_metadata(metadata)
      metadata.each_with_object({}) do |(key, value), out|
        next if SKIPPED_METADATA.include?(key)

        out[key] = value if plain?(key) && plain?(value)
      end
    end

    def plain?(value, depth = 0)
      case value
      when String, Symbol, Numeric, true, false, nil then true
      when Array then depth < 3 && value.all? { |v| plain?(v, depth + 1) }
      when Hash then depth < 3 && value.all? { |k, v| plain?(k, depth + 1) && plain?(v, depth + 1) }
      else false
      end
    end
  end
end
