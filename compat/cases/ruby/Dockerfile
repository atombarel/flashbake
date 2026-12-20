FROM ruby:3.4-alpine
WORKDIR /srv
COPY --chmod=0555 total.rb .
RUN ruby -c total.rb
USER 1234:1234
ENTRYPOINT ["ruby", "total.rb"]
