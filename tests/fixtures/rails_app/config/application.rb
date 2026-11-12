require "rails"
require "active_record/railtie"
require "action_controller/railtie"
require "action_view/railtie"

module FixtureApp
  class Application < Rails::Application
    config.root = File.expand_path("..", __dir__)
    config.load_defaults Rails::VERSION::STRING.to_f
    config.secret_key_base = "fixture"
    config.logger = Logger.new(IO::NULL)
  end
end
