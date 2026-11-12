require "rails_helper"

RSpec.describe Post, type: :model do
  it "requires a title" do
    expect(Post.new(title: "")).not_to be_valid
  end

  it "summarises with its comment count" do
    post = Post.create!(title: "Hello")
    post.comments.create!(text: "first")
    expect(post.summary).to eq("Hello (1)")
  end
end
