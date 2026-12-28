-- Applicant list filtered by the status of each applicant's latest notice mail.
select max(r.round_id), a.posting_id, a.application_id
from application a
join posting p on p.posting_id = a.posting_id and p.active = 1 and p.company_id = 7 and p.space_id = 3
join review r on r.application_id = a.application_id and r.deleted = 0
join review_sector s on s.review_id = r.review_id
left join mail m on m.application_id = a.application_id
  and m.notice_id is not null
  and m.mail_id = (
    select max(m2.mail_id) from mail m2
    where m2.application_id = a.application_id and m2.notice_id is not null
  )
where (a.submitted_at >= '2025-02-02' and a.submitted_at < '2026-02-03'
    or a.created_at >= '2025-02-02' and a.created_at < '2026-02-03')
  and m.status in ('DELIVERY', 'OPEN', 'CLICK')
  and a.deleted = 0
group by s.review_sector_id
order by a.application_id desc
limit 0, 30;
