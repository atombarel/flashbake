FROM python:3.12-slim AS build
RUN --mount=type=cache,target=/root/.cache/pip pip install --no-compile --target=/opt asgiref==3.8.1 sqlparse==0.5.3
COPY django /opt/django
RUN python -m compileall -q --invalidation-mode checked-hash /opt
FROM python:3.12-slim
COPY --from=build /opt /opt
ENV PYTHONPATH=/opt
USER 1001:1001
WORKDIR /tmp
CMD ["sh","-ec","python -m django startproject portal && cd portal && python manage.py migrate --noinput && python manage.py shell -c \"from django.contrib.auth.models import User; User.objects.create_user('case'); print(User.objects.get().username)\""]
