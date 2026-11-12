require "rails_helper"

RSpec.describe "Posts", type: :request do
  it "lists posts" do
    Post.create!(title: "Hello")
    get "/posts"
    expect(response).to have_http_status(:success)
    expect(response.body).to include("All posts").and include("HELLO - Hello (0)")
  end
end
