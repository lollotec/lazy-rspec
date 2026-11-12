# frozen_string_literal: true

module LazyRspec
  # Keeps a Rails app loading its code lazily under the runner.
  #
  # With eager loading every file under app/ is read while the app boots, so
  # every spec file would depend on all of them and any edit would re-run the
  # whole suite. Rails' generated test environment turns eager loading on
  # whenever CI is set.
  module Rails
    module_function

    # Call before the app's environment is loaded.
    def prepare
      return unless File.file?("config/application.rb")

      begin
        require "rails"
      rescue LoadError
        return
      end
      return if defined?(Railtie)

      # Hooks run after config/environments/test.rb, so this wins.
      const_set(:Railtie, Class.new(::Rails::Railtie) do
        config.before_initialize { |app| app.config.eager_load = false }
      end)
    end

    # Call after the app has booted.
    def verify
      return unless defined?(::Rails.application) && ::Rails.application
      return unless ::Rails.application.config.eager_load

      abort "lazy-rspec: the Rails app booted with eager loading on, so every spec would depend on " \
            "every file. Something set config.eager_load after initialization began; remove it for " \
            "the test environment."
    end
  end
end
